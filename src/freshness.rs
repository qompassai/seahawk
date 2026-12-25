//! Capture freshness ledger — the stale-frame cure (2026-12-24).
//!
//! Incident record: two Seahawk playthroughs (Delilah parity §9(d);
//! Yusha parity RECORD §6) reported the broker "re-serving stale
//! frames". Investigation (hatch
//! `~/workspace/seahawk-stale-frame-cure-20261224/RECORD.md`)
//! established that the broker holds no frame cache: every observe
//! is a fresh X11 GetImage of the root window at call time, and a
//! deterministic counter-client reproduction (500 observes across
//! direct-draw and pixmap-present modes) showed zero digest
//! regressions. The frames that repeated were the *screen itself*
//! standing still — a target app that stops presenting new frames
//! (a paused game under its settings overlay is the Delilah shape)
//! leaves a genuinely frozen screen, and a bare observe could not
//! distinguish that from a live one. That indistinguishability is
//! the broker-side defect this module cures:
//!
//! * Every served capture is registered here and reported with
//!   freshness evidence (broker capture sequence, wall timestamp,
//!   repeat linkage), so a repeated frame is mechanically visible
//!   as a repeat — never silently re-served as if new.
//! * A caller that needs proof of life passes `require_fresh` (or
//!   `must_differ_from`): the observe then polls captures until the
//!   digest changes or a bounded deadline passes, and fails loudly
//!   with `seahawk_stale_frame` instead of serving the frozen
//!   frame. Static screens stay observable without the flag; the
//!   flag is the caller's demand for a *changed* frame.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::gui::GuiError;
use crate::policy::codes;

/// Retained marks per app. Freshness evidence is exact inside this
/// window and says so (`first_seen_seq` is the earliest *retained*
/// mark with the digest).
pub const MAX_MARKS_PER_APP: usize = 256;
/// Poll cadence of a freshness-demanding observe.
pub const FRESH_POLL_MS: u64 = 50;
/// Default freshness deadline when the caller sets none.
pub const FRESH_DEADLINE_DEFAULT_MS: u64 = 2_000;
/// Hard bound on the freshness deadline (Tiger bound, refused
/// rather than clamped).
pub const FRESH_DEADLINE_MAX_MS: u64 = 10_000;

/// Wall-clock milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// One registered capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureMark {
    pub seq: u64,
    pub at_ms: u64,
    pub digest: String,
}

/// The freshness evidence for one served capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FreshnessReport {
    /// Broker-global capture sequence of this capture.
    pub capture_seq: u64,
    /// Wall-clock time of this capture (ms since epoch).
    pub captured_at_ms: u64,
    /// This digest equals the immediately previous capture's digest
    /// for the same app: the screen did not change between them.
    pub repeat_of_previous: bool,
    /// Sequence of the immediately previous capture for this app.
    pub previous_seq: Option<u64>,
    /// Earliest retained sequence carrying this digest for this
    /// app (the frame's first appearance in the retained window).
    pub first_seen_seq: u64,
    /// How many retained captures for this app carry this digest.
    pub same_digest_served: u64,
}

impl FreshnessReport {
    pub fn to_json(&self) -> Value {
        json!({
            "capture_seq": self.capture_seq,
            "captured_at_ms": self.captured_at_ms,
            "repeat_of_previous": self.repeat_of_previous,
            "previous_seq": self.previous_seq,
            "first_seen_seq": self.first_seen_seq,
            "same_digest_served": self.same_digest_served,
        })
    }
}

/// The broker's per-app capture ledger. Interior-mutable and
/// shared across the async server; registration is the only
/// mutation and it is total (it cannot fail a capture).
#[derive(Default)]
pub struct CaptureLedger {
    seq: AtomicU64,
    inner: Mutex<HashMap<String, VecDeque<CaptureMark>>>,
}

impl CaptureLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers one capture for `app` and returns its freshness
    /// evidence. Digests repeat freely; the ledger never judges —
    /// the report carries the facts.
    pub fn register(&self, app: &str, digest: &str) -> FreshnessReport {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let at_ms = now_ms();
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let marks = inner.entry(app.to_string()).or_default();
        let previous = marks.back().cloned();
        let repeat_of_previous = previous
            .as_ref()
            .map(|m| m.digest == digest)
            .unwrap_or(false);
        marks.push_back(CaptureMark {
            seq,
            at_ms,
            digest: digest.to_string(),
        });
        while marks.len() > MAX_MARKS_PER_APP {
            marks.pop_front();
        }
        let first_seen_seq = marks
            .iter()
            .filter(|m| m.digest == digest)
            .map(|m| m.seq)
            .min()
            .unwrap_or(seq);
        let same_digest_served = marks.iter().filter(|m| m.digest == digest).count() as u64;
        FreshnessReport {
            capture_seq: seq,
            captured_at_ms: at_ms,
            repeat_of_previous,
            previous_seq: previous.map(|m| m.seq),
            first_seen_seq,
            same_digest_served,
        }
    }

    /// The digest of the most recent registered capture for `app`,
    /// if any. This is the baseline a `require_fresh` call compares
    /// against: the last frame the broker served for the app.
    pub fn last_digest(&self, app: &str) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .get(app)
            .and_then(|m| m.back())
            .map(|m| m.digest.clone())
    }
}

/// A caller's freshness demand, parsed from observe arguments.
/// `None` (no demand) is the historical behaviour plus evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FreshnessRequest {
    /// The frame the served digest must differ from: the caller's
    /// `must_differ_from` when given, else the broker's last served
    /// digest for the app (captured by the caller of `parse` via
    /// `resolve_baseline`).
    pub must_differ_from: Option<String>,
    /// Bounded wait for a differing frame before failing loudly.
    pub deadline_ms: u64,
}

impl FreshnessRequest {
    /// Parses `require_fresh` / `must_differ_from` /
    /// `fresh_deadline_ms` from observe arguments. Returns `None`
    /// when no freshness is demanded. Malformed values are refused
    /// (bad arguments), never silently ignored — a freshness demand
    /// that cannot be honoured must not degrade to a plain observe.
    pub fn parse(args: &Value) -> Result<Option<Self>, GuiError> {
        let require_fresh = match args.get("require_fresh") {
            None => false,
            Some(v) => v.as_bool().ok_or_else(|| {
                GuiError::bad_arguments("argument \"require_fresh\" must be a boolean")
            })?,
        };
        let must_differ_from = match args.get("must_differ_from") {
            None => None,
            Some(v) => Some(
                v.as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        GuiError::bad_arguments(
                            "argument \"must_differ_from\" must be a frame digest string",
                        )
                    })?
                    .to_string(),
            ),
        };
        if !require_fresh && must_differ_from.is_none() {
            return Ok(None);
        }
        let deadline_ms = match args.get("fresh_deadline_ms") {
            None => FRESH_DEADLINE_DEFAULT_MS,
            Some(v) => {
                let n = v.as_u64().ok_or_else(|| {
                    GuiError::bad_arguments(
                        "argument \"fresh_deadline_ms\" must be a non-negative integer",
                    )
                })?;
                if n > FRESH_DEADLINE_MAX_MS {
                    return Err(GuiError::bad_arguments(format!(
                        "argument \"fresh_deadline_ms\" is out of bounds (0..={FRESH_DEADLINE_MAX_MS})"
                    )));
                }
                n
            }
        };
        Ok(Some(Self {
            must_differ_from,
            deadline_ms,
        }))
    }

    /// Fills the comparison baseline for a bare `require_fresh`
    /// demand: the broker's last served digest for the app. A
    /// `must_differ_from` demand already carries its baseline.
    pub fn resolve_baseline(&mut self, last_served: Option<String>) {
        if self.must_differ_from.is_none() {
            self.must_differ_from = last_served;
        }
    }

    /// Whether `digest` satisfies the demand. With no baseline
    /// (nothing served for the app yet) any frame satisfies it:
    /// there is no earlier frame it could be a repeat of.
    pub fn satisfied_by(&self, digest: &str) -> bool {
        match &self.must_differ_from {
            None => true,
            Some(baseline) => digest != baseline,
        }
    }

    /// The loud failure for an unsatisfied demand at its deadline:
    /// the screen did not change inside the window, so no current
    /// *changed* frame exists to serve.
    pub fn stale_error(&self, app: &str, digest: &str) -> GuiError {
        GuiError::new(
            codes::STALE_FRAME,
            format!(
                "the screen of {app} did not change within {} ms: every capture in the \
                 freshness window had digest {digest}, so the frame would be a repeat of \
                 the previously served frame. The target application may be paused or \
                 not presenting new frames (a settings overlay is the known shape). \
                 Observe without require_fresh to read the frozen screen, with its \
                 freshness evidence attached.",
                self.deadline_ms
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: Value) -> Value {
        v
    }

    #[test]
    fn ledger_reports_repeats_and_first_seen() {
        let ledger = CaptureLedger::new();
        let first = ledger.register("app", "aaa");
        assert_eq!(first.capture_seq, 1);
        assert!(!first.repeat_of_previous);
        assert_eq!(first.previous_seq, None);
        assert_eq!(first.first_seen_seq, 1);
        assert_eq!(first.same_digest_served, 1);

        let second = ledger.register("app", "aaa");
        assert!(second.repeat_of_previous);
        assert_eq!(second.previous_seq, Some(1));
        assert_eq!(second.first_seen_seq, 1);
        assert_eq!(second.same_digest_served, 2);

        let third = ledger.register("app", "bbb");
        assert!(!third.repeat_of_previous);
        assert_eq!(third.first_seen_seq, 3);
        assert_eq!(ledger.last_digest("app"), Some("bbb".to_string()));
        assert_eq!(ledger.last_digest("other"), None);
    }

    #[test]
    fn ledger_window_is_bounded() {
        let ledger = CaptureLedger::new();
        for i in 0..(MAX_MARKS_PER_APP + 10) {
            ledger.register("app", &format!("d{i}"));
        }
        let report = ledger.register("app", "d0");
        // d0's first mark was evicted; first_seen is this capture.
        assert_eq!(report.first_seen_seq, report.capture_seq);
        assert_eq!(report.same_digest_served, 1);
    }

    #[test]
    fn ledger_apps_are_independent() {
        let ledger = CaptureLedger::new();
        ledger.register("a", "same");
        let report = ledger.register("b", "same");
        assert!(!report.repeat_of_previous);
        assert_eq!(report.same_digest_served, 1);
    }

    #[test]
    fn parse_no_demand_is_none() {
        assert_eq!(FreshnessRequest::parse(&args(json!({}))).unwrap(), None);
        assert_eq!(
            FreshnessRequest::parse(&args(json!({"require_fresh": false}))).unwrap(),
            None
        );
    }

    #[test]
    fn parse_demands_and_bounds() {
        let req = FreshnessRequest::parse(&args(json!({"require_fresh": true})))
            .unwrap()
            .unwrap();
        assert_eq!(req.deadline_ms, FRESH_DEADLINE_DEFAULT_MS);
        assert_eq!(req.must_differ_from, None);

        let req = FreshnessRequest::parse(&args(json!({
            "must_differ_from": "abc", "fresh_deadline_ms": 500
        })))
        .unwrap()
        .unwrap();
        assert_eq!(req.must_differ_from, Some("abc".to_string()));
        assert_eq!(req.deadline_ms, 500);

        assert!(
            FreshnessRequest::parse(&args(json!({
                "require_fresh": true, "fresh_deadline_ms": FRESH_DEADLINE_MAX_MS + 1
            })))
            .is_err()
        );
        assert!(FreshnessRequest::parse(&args(json!({"require_fresh": "yes"}))).is_err());
        assert!(FreshnessRequest::parse(&args(json!({"must_differ_from": ""}))).is_err());
    }

    #[test]
    fn satisfaction_compares_against_baseline() {
        let mut req = FreshnessRequest::parse(&args(json!({"require_fresh": true})))
            .unwrap()
            .unwrap();
        // No baseline yet: anything satisfies.
        assert!(req.satisfied_by("anything"));
        req.resolve_baseline(Some("served".to_string()));
        assert!(!req.satisfied_by("served"));
        assert!(req.satisfied_by("changed"));
        // An explicit baseline is never overwritten by resolve.
        let mut req = FreshnessRequest::parse(&args(json!({"must_differ_from": "pinned"})))
            .unwrap()
            .unwrap();
        req.resolve_baseline(Some("served".to_string()));
        assert_eq!(req.must_differ_from, Some("pinned".to_string()));
    }

    #[test]
    fn stale_error_carries_the_code() {
        let req = FreshnessRequest::parse(&args(json!({"require_fresh": true})))
            .unwrap()
            .unwrap();
        let err = req.stale_error("game", "deadbeef");
        assert_eq!(err.code, codes::STALE_FRAME);
        assert!(err.message.contains("did not change"));
    }
}
