//! Timed input sequences — server-side execution of a caller-
//! submitted input timeline (2026-12-25).
//!
//! The gap this closes (Yusha parity RECORD §9, run 2): a
//! playthrough drives a real-time game through the broker one
//! command at a time, and per-command latency means the game
//! runs unobserved between commands. Fine inputs are not
//! executable at that cadence — jump windows of a few ticks,
//! boss press budgets of ~55 to ~430 presses — and a full
//! campaign does not fit a driver window (run 2: 368 commands,
//! capped in scene 2 of ~26; the build itself was sim-proven
//! completable — the channel was the limit).
//!
//! The surface: `gui.<app>.sequence` (actuate class, alongside
//! the per-app observe/actuate pair). The caller submits the
//! whole timeline ONCE — key down/up events at millisecond
//! offsets, holds, chords spelled as multi-key specs — plus
//! digest checkpoints at caller-chosen offsets. The broker
//! validates the timeline up front (bounds, ordering, and a
//! press/release state machine, all before any input), then
//! executes it server-side against the registered window on a
//! monotonic deadline schedule: every event group is anchored
//! to the run's start instant, never to the previous group's
//! completion, so capture time and issue time cannot drift
//! the cadence. Checkpoints capture the window at their
//! offset (after that offset's events are issued and flushed)
//! and the frames register in the freshness ledger like every
//! other served capture, so a repeated checkpoint frame is
//! mechanically visible as a repeat.
//!
//! Grammar notes, both deliberate:
//! * A spec that is a single modifier word (`shift`, `ctrl`,
//!   `alt`, `super`) names that modifier key itself, so it can
//!   be held across other events — the dash the chord grammar
//!   cannot express (there `shift` is modifier-only) is
//!   `down shift, tap right, up shift` here.
//! * Keys still up when the timeline ends are released by the
//!   executor's guard and named in the report
//!   (`released_at_end`): there is no key-down without its
//!   key-up inside one call, exactly as for chords.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::gui::{
    GuiError, GuiResult, KEYSYM_SHIFT_L, MAX_KEY_SPEC_CHARS, modifier_keysym, parse_key_spec,
};

/// Hard bound on the expanded event stream (a `hold_ms` entry
/// expands to a down/up pair before this bound is judged).
/// The largest observed playthrough need is a ~430-press boss
/// budget (860 events); this bound holds several scenes of
/// that, and a timeline past it is refused, never truncated.
pub const MAX_SEQ_EVENTS: usize = 8192;

/// Hard bound on one sequence's span, first event to last
/// event or checkpoint: 10 minutes. A campaign is driven as
/// a series of sequence calls (one per scene or boss), each
/// returning its own checkpoint evidence.
pub const MAX_SEQ_DURATION_MS: u64 = 600_000;

/// Hard bound on checkpoints per sequence: each checkpoint is
/// a window capture, and captures are the run's evidence —
/// 128 is far past any scene's worth of proof points.
pub const MAX_SEQ_CHECKPOINTS: usize = 128;

/// Hard bound on a checkpoint label's length, in chars.
pub const MAX_SEQ_LABEL_CHARS: usize = 64;

/// The final slice of each group's wait is a spin, not a
/// sleep: `thread::sleep` alone overshoots by the OS timer
/// granularity, which is the error class this surface exists
/// to remove. The spin is bounded to this tail per group.
const SPIN_TAIL: Duration = Duration::from_millis(1);

// ---------------------------------------------------------------------------
// Spec (caller level: key spec strings, pre-resolution)
// ---------------------------------------------------------------------------

/// One event of the submitted timeline, after `hold_ms`
/// expansion: a press or a release of one key spec at an
/// absolute offset from the sequence start.
#[derive(Clone, Debug, PartialEq)]
pub struct SeqEventSpec {
    pub at_ms: u64,
    pub spec: String,
    pub press: bool,
}

/// One caller-named capture point.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckpointSpec {
    pub at_ms: u64,
    pub label: Option<String>,
}

/// A validated sequence: the expanded, time-ordered event
/// stream and checkpoints, the span, and the specs still
/// down at the end (the executor releases them and the
/// report names them).
#[derive(Clone, Debug, PartialEq)]
pub struct SequenceSpec {
    pub events: Vec<SeqEventSpec>,
    pub checkpoints: Vec<CheckpointSpec>,
    pub duration_ms: u64,
    pub released_at_end: Vec<String>,
}

/// The keysym set one spec presses, sorted and deduplicated:
/// its modifiers, its main key, the Shift an uppercase main
/// keysym implicitly occupies — or, for a standalone modifier
/// word, that modifier alone. This is the identity the
/// press/release state machine judges; the backend repeats
/// the same discipline on resolved keycodes, which is
/// authoritative for layout-level aliases.
fn spec_keyset(spec: &str) -> GuiResult<Vec<u32>> {
    let trimmed = spec.trim();
    if !trimmed.contains('+')
        && let Some(keysym) = modifier_keysym(&trimmed.to_lowercase())
    {
        return Ok(vec![keysym]);
    }
    let parsed = parse_key_spec(spec)?;
    let mut set: Vec<u32> = parsed.modifiers.iter().map(|(_, keysym)| *keysym).collect();
    set.push(parsed.main.1);
    if (0x41..=0x5a).contains(&parsed.main.1) {
        set.push(KEYSYM_SHIFT_L);
    }
    set.sort_unstable();
    set.dedup();
    Ok(set)
}

/// A bounded millisecond field of a sequence entry: present
/// values must be integers in 0..=MAX_SEQ_DURATION_MS —
/// negative, fractional, string, and over-bound values are
/// refused, never clamped (the chord entries' discipline).
fn bounded_ms(value: &Value, field: &str, ctx: &str) -> GuiResult<u64> {
    let ms = value.as_i64().ok_or_else(|| {
        GuiError::bad_arguments(format!(
            "{ctx}: \"{field}\" must be an integer number of milliseconds"
        ))
    })?;
    if ms < 0 || ms > MAX_SEQ_DURATION_MS as i64 {
        return Err(GuiError::bad_arguments(format!(
            "{ctx}: \"{field}\" is out of bounds (0..={MAX_SEQ_DURATION_MS})"
        )));
    }
    Ok(ms as u64)
}

/// Parses and validates the `gui.<app>.sequence` arguments.
/// Everything in this function is pre-flight: a refusal here
/// means zero input was delivered.
pub fn parse_sequence(args: &Value) -> GuiResult<SequenceSpec> {
    let raw_events = args
        .get("events")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            GuiError::bad_arguments("sequence requires an \"events\" array of timeline entries")
        })?;
    if raw_events.is_empty() || raw_events.len() > MAX_SEQ_EVENTS {
        return Err(GuiError::bad_arguments(format!(
            "\"events\" must hold 1..={MAX_SEQ_EVENTS} entries"
        )));
    }
    let mut events: Vec<SeqEventSpec> = Vec::with_capacity(raw_events.len() * 2);
    let mut previous_at: Option<u64> = None;
    for (index, item) in raw_events.iter().enumerate() {
        let ctx = format!("sequence entry {index}");
        let obj = item
            .as_object()
            .ok_or_else(|| GuiError::bad_arguments(format!("{ctx} must be an object")))?;
        let at_ms = bounded_ms(
            obj.get("at_ms").ok_or_else(|| {
                GuiError::bad_arguments(format!("{ctx} requires an integer \"at_ms\""))
            })?,
            "at_ms",
            &ctx,
        )?;
        if let Some(prev) = previous_at
            && at_ms < prev
        {
            return Err(GuiError::bad_arguments(format!(
                "{ctx}: \"at_ms\" {at_ms} goes backwards (previous entry at {prev}); \
                 a timeline is submitted in non-decreasing offset order"
            )));
        }
        previous_at = Some(at_ms);
        let spec = obj.get("key").and_then(Value::as_str).ok_or_else(|| {
            GuiError::bad_arguments(format!("{ctx} requires a string \"key\" spec"))
        })?;
        if spec.is_empty() || spec.chars().count() > MAX_KEY_SPEC_CHARS {
            return Err(GuiError::bad_arguments(format!(
                "{ctx}: \"key\" must be 1..={MAX_KEY_SPEC_CHARS} characters"
            )));
        }
        // Grammar is validated now, at keysym level, by the
        // same function the state machine judges with — it
        // knows the standalone-modifier form the chord
        // grammar's spec check would refuse. Resolution to
        // this server's keycodes is the backend's step and
        // re-validates there.
        spec_keyset(spec)?;
        let spec = spec.to_string();
        match (obj.get("action"), obj.get("hold_ms")) {
            (Some(action), None) => {
                let press = match action.as_str() {
                    Some("down") => true,
                    Some("up") => false,
                    _ => {
                        return Err(GuiError::bad_arguments(format!(
                            "{ctx}: \"action\" must be \"down\" or \"up\""
                        )));
                    }
                };
                events.push(SeqEventSpec { at_ms, spec, press });
            }
            (None, Some(hold)) => {
                let hold_ms = bounded_ms(hold, "hold_ms", &ctx)?;
                let up_at = at_ms.checked_add(hold_ms).filter(|end| *end <= MAX_SEQ_DURATION_MS)
                    .ok_or_else(|| {
                        GuiError::bad_arguments(format!(
                            "{ctx}: at_ms + hold_ms exceeds the {MAX_SEQ_DURATION_MS} ms sequence bound"
                        ))
                    })?;
                events.push(SeqEventSpec {
                    at_ms,
                    spec: spec.clone(),
                    press: true,
                });
                events.push(SeqEventSpec {
                    at_ms: up_at,
                    spec,
                    press: false,
                });
            }
            (Some(_), Some(_)) => {
                return Err(GuiError::bad_arguments(format!(
                    "{ctx}: give exactly one of \"action\" or \"hold_ms\""
                )));
            }
            (None, None) => {
                return Err(GuiError::bad_arguments(format!(
                    "{ctx}: give exactly one of \"action\" (\"down\"/\"up\") or \"hold_ms\""
                )));
            }
        }
    }
    if events.len() > MAX_SEQ_EVENTS {
        return Err(GuiError::bad_arguments(format!(
            "\"events\" expands to {} events (hold entries count twice), over the {MAX_SEQ_EVENTS} bound",
            events.len()
        )));
    }
    // The expanded stream in execution order: a stable sort by
    // offset, so a hold's release lands at its own instant even
    // when later entries were submitted before it, and entries
    // at one instant keep submission order.
    events.sort_by_key(|event| event.at_ms);
    let released_at_end = validate_state_machine(&events)?;
    let checkpoints = parse_checkpoints(args)?;
    let duration_ms = events
        .last()
        .map(|event| event.at_ms)
        .unwrap_or(0)
        .max(checkpoints.last().map(|cp| cp.at_ms).unwrap_or(0));
    Ok(SequenceSpec {
        events,
        checkpoints,
        duration_ms,
        released_at_end,
    })
}

/// The press/release state machine over the expanded stream:
/// a press whose keysym set overlaps anything currently down
/// is refused (a double-press corrupts release bookkeeping),
/// a release whose set is not exactly a held set is refused,
/// and whatever is still down at the end is returned for the
/// report — the executor's guard releases it, and the report
/// names it, so nothing about the ending is silent.
fn validate_state_machine(events: &[SeqEventSpec]) -> GuiResult<Vec<String>> {
    let mut held_by_key: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut held_sets: HashMap<Vec<u32>, String> = HashMap::new();
    for event in events {
        let set = spec_keyset(&event.spec)?;
        if event.press {
            for keysym in &set {
                if let Some(owner_set) = held_by_key.get(keysym) {
                    let owner = held_sets.get(owner_set).cloned().unwrap_or_default();
                    return Err(GuiError::bad_arguments(format!(
                        "sequence presses {:?} at {} ms while {:?} is still down \
                         (keysym {keysym:#x} shared): a key cannot go down twice \
                         without coming up",
                        event.spec, event.at_ms, owner
                    )));
                }
            }
            for keysym in &set {
                held_by_key.insert(*keysym, set.clone());
            }
            held_sets.insert(set, event.spec.clone());
        } else {
            match held_sets.remove(&set) {
                Some(_) => {
                    for keysym in &set {
                        held_by_key.remove(keysym);
                    }
                }
                None => {
                    return Err(GuiError::bad_arguments(format!(
                        "sequence releases {:?} at {} ms, but that key set is not down",
                        event.spec, event.at_ms
                    )));
                }
            }
        }
    }
    let mut trailing: Vec<String> = held_sets.into_values().collect();
    trailing.sort();
    Ok(trailing)
}

fn parse_checkpoints(args: &Value) -> GuiResult<Vec<CheckpointSpec>> {
    let Some(raw) = args.get("checkpoints") else {
        return Ok(Vec::new());
    };
    let items = raw.as_array().ok_or_else(|| {
        GuiError::bad_arguments("\"checkpoints\" must be an array of capture points")
    })?;
    if items.len() > MAX_SEQ_CHECKPOINTS {
        return Err(GuiError::bad_arguments(format!(
            "\"checkpoints\" must hold at most {MAX_SEQ_CHECKPOINTS} entries"
        )));
    }
    let mut checkpoints: Vec<CheckpointSpec> = Vec::with_capacity(items.len());
    let mut previous_at: Option<u64> = None;
    for (index, item) in items.iter().enumerate() {
        let ctx = format!("checkpoint {index}");
        let obj = item
            .as_object()
            .ok_or_else(|| GuiError::bad_arguments(format!("{ctx} must be an object")))?;
        let at_ms = bounded_ms(
            obj.get("at_ms").ok_or_else(|| {
                GuiError::bad_arguments(format!("{ctx} requires an integer \"at_ms\""))
            })?,
            "at_ms",
            &ctx,
        )?;
        if let Some(prev) = previous_at
            && at_ms < prev
        {
            return Err(GuiError::bad_arguments(format!(
                "{ctx}: \"at_ms\" {at_ms} goes backwards (previous checkpoint at {prev}); \
                 checkpoints are submitted in non-decreasing offset order"
            )));
        }
        previous_at = Some(at_ms);
        let label = match obj.get("label") {
            None => None,
            Some(Value::String(text)) => {
                if text.chars().count() > MAX_SEQ_LABEL_CHARS {
                    return Err(GuiError::bad_arguments(format!(
                        "{ctx}: \"label\" is over the {MAX_SEQ_LABEL_CHARS}-character bound"
                    )));
                }
                Some(text.clone())
            }
            Some(_) => {
                return Err(GuiError::bad_arguments(format!(
                    "{ctx}: \"label\" must be a string"
                )));
            }
        };
        checkpoints.push(CheckpointSpec { at_ms, label });
    }
    Ok(checkpoints)
}

// ---------------------------------------------------------------------------
// Schedule (backend level: resolved keycodes, grouped by offset)
// ---------------------------------------------------------------------------

/// One resolved input event: a keycode press or release.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedSeqEvent {
    pub keycode: u8,
    pub press: bool,
}

/// Everything that happens at one offset: the input events to
/// issue (in stream order), then the checkpoints to capture
/// (indices into the spec's checkpoint list, in submission
/// order). Events precede checkpoints at one instant — the
/// checkpoint observes the state the offset's input produced.
#[derive(Clone, Debug, PartialEq)]
pub struct SeqGroup {
    pub at_ms: u64,
    pub events: Vec<ResolvedSeqEvent>,
    pub checkpoints: Vec<usize>,
}

/// Groups a resolved stream (already in execution order) and
/// the checkpoints into offset groups. Both inputs are
/// non-decreasing in `at_ms`; the merge preserves that.
pub fn group_schedule(
    events: &[(u64, ResolvedSeqEvent)],
    checkpoints: &[CheckpointSpec],
) -> Vec<SeqGroup> {
    fn open_group(groups: &mut Vec<SeqGroup>, at_ms: u64) {
        if groups.last().map(|g| g.at_ms) != Some(at_ms) {
            groups.push(SeqGroup {
                at_ms,
                events: Vec::new(),
                checkpoints: Vec::new(),
            });
        }
    }
    let mut groups: Vec<SeqGroup> = Vec::new();
    let mut cp_index = 0;
    for (at_ms, event) in events {
        while cp_index < checkpoints.len() && checkpoints[cp_index].at_ms < *at_ms {
            open_group(&mut groups, checkpoints[cp_index].at_ms);
            groups
                .last_mut()
                .expect("group opened")
                .checkpoints
                .push(cp_index);
            cp_index += 1;
        }
        open_group(&mut groups, *at_ms);
        groups.last_mut().expect("group opened").events.push(*event);
    }
    while cp_index < checkpoints.len() {
        open_group(&mut groups, checkpoints[cp_index].at_ms);
        groups
            .last_mut()
            .expect("group opened")
            .checkpoints
            .push(cp_index);
        cp_index += 1;
    }
    groups
}

// ---------------------------------------------------------------------------
// Execution (deadline-anchored, over a sink the backend wires)
// ---------------------------------------------------------------------------

/// The executor's hands: the backend's press/release/flush
/// and its window capture. Errors are messages; the executor
/// decides what they mean (an input error aborts the run, a
/// capture error is recorded against its checkpoint and the
/// run continues — the timeline is the caller's script and a
/// failed screenshot must not strand it half-pressed).
pub trait SeqSink {
    type Shot;
    fn press(&mut self, keycode: u8) -> Result<(), String>;
    fn release(&mut self, keycode: u8) -> Result<(), String>;
    fn flush(&mut self) -> Result<(), String>;
    fn capture(&mut self, checkpoint: &CheckpointSpec) -> Result<Self::Shot, String>;
}

/// What one checkpoint produced: its shot, or the capture
/// error that stands in its place.
pub struct CheckpointResult<Shot> {
    pub index: usize,
    pub at_ms: u64,
    /// Offset at which the capture completed, milliseconds
    /// after the run's start. `None` when the capture failed.
    pub captured_at_ms: Option<u64>,
    pub shot: Option<Shot>,
    pub error: Option<String>,
}

/// Measured scheduling error over the run's groups: each
/// group's issue instant against its anchored deadline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimingStats {
    pub groups: usize,
    pub max_late_ms: u64,
    pub max_early_ms: u64,
    pub mean_abs_err_ms: f64,
}

impl TimingStats {
    pub fn to_json(&self) -> Value {
        json!({
            "groups": self.groups,
            "max_late_ms": self.max_late_ms,
            "max_early_ms": self.max_early_ms,
            "mean_abs_err_ms": (self.mean_abs_err_ms * 1000.0).round() / 1000.0,
        })
    }
}

/// The run's outcome. `completed` is false only when an
/// input error aborted execution; the abort message names
/// the offset and the failure, and `events_issued` counts
/// what actually went down the wire before it.
pub struct SeqRun<Shot> {
    pub completed: bool,
    pub abort: Option<String>,
    pub events_issued: usize,
    pub checkpoints: Vec<CheckpointResult<Shot>>,
    pub timing: TimingStats,
    pub wall_ms: u64,
}

/// Waits until `t0 + at_ms` on the monotonic clock: sleeps
/// the bulk, spins the bounded tail. The deadline is always
/// recomputed from `t0`, never accumulated from the previous
/// group's completion — the anti-drift discipline.
fn wait_until(t0: Instant, at_ms: u64) {
    let target = t0 + Duration::from_millis(at_ms);
    loop {
        let now = Instant::now();
        if now >= target {
            return;
        }
        let remain = target - now;
        if remain > SPIN_TAIL {
            std::thread::sleep(remain - SPIN_TAIL);
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Executes the grouped schedule against the sink. Pure
/// scheduling: all X11 (or fake) behaviour is the sink's.
pub fn run_schedule<S: SeqSink>(
    groups: &[SeqGroup],
    checkpoints: &[CheckpointSpec],
    sink: &mut S,
) -> SeqRun<S::Shot> {
    let t0 = Instant::now();
    let mut issued = 0usize;
    let mut results: Vec<CheckpointResult<S::Shot>> = Vec::new();
    let mut abort: Option<String> = None;
    let mut err_sum = 0.0f64;
    let mut err_groups = 0usize;
    let mut max_late = 0.0f64;
    let mut max_early = 0.0f64;
    'outer: for group in groups {
        wait_until(t0, group.at_ms);
        let err = t0.elapsed().as_secs_f64() * 1000.0 - group.at_ms as f64;
        err_sum += err.abs();
        err_groups += 1;
        if err > max_late {
            max_late = err;
        }
        if -err > max_early {
            max_early = -err;
        }
        for event in &group.events {
            let outcome = if event.press {
                sink.press(event.keycode)
            } else {
                sink.release(event.keycode)
            };
            match outcome {
                Ok(()) => issued += 1,
                Err(message) => {
                    abort = Some(format!(
                        "input failed at {} ms ({} event {}): {message}",
                        group.at_ms,
                        if event.press { "press" } else { "release" },
                        issued + 1
                    ));
                    break 'outer;
                }
            }
        }
        if !group.events.is_empty()
            && let Err(message) = sink.flush()
        {
            abort = Some(format!("flush failed at {} ms: {message}", group.at_ms));
            break 'outer;
        }
        for &index in &group.checkpoints {
            let checkpoint = &checkpoints[index];
            match sink.capture(checkpoint) {
                Ok(shot) => results.push(CheckpointResult {
                    index,
                    at_ms: checkpoint.at_ms,
                    captured_at_ms: Some(t0.elapsed().as_millis() as u64),
                    shot: Some(shot),
                    error: None,
                }),
                Err(message) => results.push(CheckpointResult {
                    index,
                    at_ms: checkpoint.at_ms,
                    captured_at_ms: None,
                    shot: None,
                    error: Some(message),
                }),
            }
        }
    }
    SeqRun {
        completed: abort.is_none(),
        abort,
        events_issued: issued,
        checkpoints: results,
        timing: TimingStats {
            groups: err_groups,
            max_late_ms: max_late.ceil() as u64,
            max_early_ms: max_early.ceil() as u64,
            mean_abs_err_ms: if err_groups > 0 {
                err_sum / err_groups as f64
            } else {
                0.0
            },
        },
        wall_ms: t0.elapsed().as_millis() as u64,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn args(events: Value) -> Value {
        json!({ "events": events })
    }

    #[test]
    fn parses_down_up_and_hold_forms() {
        let spec = parse_sequence(&args(json!([
            {"at_ms": 0, "key": "right", "action": "down"},
            {"at_ms": 250, "key": "right", "action": "up"},
            {"at_ms": 300, "key": "z", "hold_ms": 120},
        ])))
        .expect("valid sequence");
        assert_eq!(spec.events.len(), 4);
        assert_eq!(spec.events[2].at_ms, 300);
        assert!(spec.events[2].press);
        assert_eq!(spec.events[3].at_ms, 420);
        assert!(!spec.events[3].press);
        assert_eq!(spec.duration_ms, 420);
        assert!(spec.released_at_end.is_empty());
    }

    #[test]
    fn standalone_modifier_is_a_holdable_key() {
        // The dash: shift held across a tap of right.
        let spec = parse_sequence(&args(json!([
            {"at_ms": 0, "key": "shift", "action": "down"},
            {"at_ms": 50, "key": "right", "hold_ms": 80},
            {"at_ms": 200, "key": "shift", "action": "up"},
        ])))
        .expect("dash sequence");
        assert_eq!(spec.events.len(), 4);
        assert!(spec.released_at_end.is_empty());
    }

    #[test]
    fn trailing_down_is_named_for_the_report() {
        let spec = parse_sequence(&args(json!([
            {"at_ms": 0, "key": "right", "action": "down"},
        ])))
        .expect("trailing down is legal");
        assert_eq!(spec.released_at_end, vec!["right".to_string()]);
    }

    #[test]
    fn refuses_unsorted_double_down_and_unmatched_up() {
        let backwards = parse_sequence(&args(json!([
            {"at_ms": 100, "key": "a", "hold_ms": 10},
            {"at_ms": 50, "key": "b", "hold_ms": 10},
        ])));
        assert!(backwards.is_err(), "backwards offsets refused");

        let double_down = parse_sequence(&args(json!([
            {"at_ms": 0, "key": "a", "action": "down"},
            {"at_ms": 10, "key": "a", "action": "down"},
        ])));
        assert!(double_down.is_err(), "double down refused");

        let overlap = parse_sequence(&args(json!([
            {"at_ms": 0, "key": "a", "action": "down"},
            {"at_ms": 10, "key": "shift+a", "action": "down"},
        ])));
        assert!(overlap.is_err(), "overlapping chord refused");

        let unmatched = parse_sequence(&args(json!([
            {"at_ms": 0, "key": "a", "action": "up"},
        ])));
        assert!(unmatched.is_err(), "up without down refused");

        let both_forms = parse_sequence(&args(json!([
            {"at_ms": 0, "key": "a", "action": "down", "hold_ms": 5},
        ])));
        assert!(both_forms.is_err(), "action + hold_ms refused");
    }

    #[test]
    fn refuses_over_bound_inputs() {
        let too_late = parse_sequence(&args(json!([
            {"at_ms": 600_001, "key": "a", "hold_ms": 1},
        ])));
        assert!(too_late.is_err());
        let hold_overflow = parse_sequence(&args(json!([
            {"at_ms": 600_000, "key": "a", "hold_ms": 1},
        ])));
        assert!(hold_overflow.is_err());
        let many: Vec<Value> = (0..=MAX_SEQ_EVENTS)
            .map(|i| json!({"at_ms": i, "key": "a", "hold_ms": 0}))
            .collect();
        assert!(parse_sequence(&args(Value::Array(many))).is_err());
        let mut with_cps = args(json!([{"at_ms": 0, "key": "a", "hold_ms": 1}]));
        with_cps["checkpoints"] = Value::Array(
            (0..=MAX_SEQ_CHECKPOINTS)
                .map(|i| json!({"at_ms": i}))
                .collect(),
        );
        assert!(parse_sequence(&with_cps).is_err());
    }

    #[test]
    fn checkpoints_parse_with_labels() {
        let mut value = args(json!([{"at_ms": 0, "key": "a", "hold_ms": 10}]));
        value["checkpoints"] = json!([{"at_ms": 5, "label": "mid"}, {"at_ms": 900}]);
        let spec = parse_sequence(&value).expect("checkpoints");
        assert_eq!(spec.checkpoints.len(), 2);
        assert_eq!(spec.checkpoints[0].label.as_deref(), Some("mid"));
        // A checkpoint past the last event extends the span.
        assert_eq!(spec.duration_ms, 900);
    }

    #[test]
    fn grouping_puts_events_before_checkpoints_at_one_offset() {
        let checkpoints = vec![
            CheckpointSpec {
                at_ms: 100,
                label: None,
            },
            CheckpointSpec {
                at_ms: 200,
                label: None,
            },
        ];
        let events = vec![
            (
                100,
                ResolvedSeqEvent {
                    keycode: 10,
                    press: true,
                },
            ),
            (
                100,
                ResolvedSeqEvent {
                    keycode: 10,
                    press: false,
                },
            ),
            (
                300,
                ResolvedSeqEvent {
                    keycode: 11,
                    press: true,
                },
            ),
        ];
        let groups = group_schedule(&events, &checkpoints);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].at_ms, 100);
        assert_eq!(groups[0].events.len(), 2);
        assert_eq!(groups[0].checkpoints, vec![0]);
        assert_eq!(groups[1].at_ms, 200);
        assert!(groups[1].events.is_empty());
        assert_eq!(groups[2].at_ms, 300);
    }

    /// A sink that records what it was asked to do, with the
    /// elapsed time of each call.
    #[derive(Default)]
    struct RecordingSink {
        log: Vec<(String, u128)>,
        fail_press_at: Option<usize>,
        presses: usize,
        fail_captures: bool,
    }

    impl SeqSink for RecordingSink {
        type Shot = String;
        fn press(&mut self, keycode: u8) -> Result<(), String> {
            self.presses += 1;
            if self.fail_press_at == Some(self.presses) {
                return Err("injected press failure".to_string());
            }
            self.log.push((format!("press {keycode}"), 0));
            Ok(())
        }
        fn release(&mut self, keycode: u8) -> Result<(), String> {
            self.log.push((format!("release {keycode}"), 0));
            Ok(())
        }
        fn flush(&mut self) -> Result<(), String> {
            self.log.push(("flush".to_string(), 0));
            Ok(())
        }
        fn capture(&mut self, checkpoint: &CheckpointSpec) -> Result<String, String> {
            if self.fail_captures {
                return Err("injected capture failure".to_string());
            }
            self.log.push((format!("capture {}", checkpoint.at_ms), 0));
            Ok(format!("shot@{}", checkpoint.at_ms))
        }
    }

    fn schedule_for(
        spec_events: &[(u64, u8, bool)],
        cps: &[u64],
    ) -> (Vec<SeqGroup>, Vec<CheckpointSpec>) {
        let checkpoints: Vec<CheckpointSpec> = cps
            .iter()
            .map(|at_ms| CheckpointSpec {
                at_ms: *at_ms,
                label: None,
            })
            .collect();
        let events: Vec<(u64, ResolvedSeqEvent)> = spec_events
            .iter()
            .map(|(at_ms, keycode, press)| {
                (
                    *at_ms,
                    ResolvedSeqEvent {
                        keycode: *keycode,
                        press: *press,
                    },
                )
            })
            .collect();
        (group_schedule(&events, &checkpoints), checkpoints)
    }

    #[test]
    fn scheduler_issues_in_order_and_captures_after_events() {
        let (groups, checkpoints) = schedule_for(
            &[
                (0, 10, true),
                (100, 10, false),
                (100, 11, true),
                (200, 11, false),
            ],
            &[100, 200],
        );
        let mut sink = RecordingSink::default();
        let run = run_schedule(&groups, &checkpoints, &mut sink);
        assert!(run.completed, "run completes: {:?}", run.abort);
        assert_eq!(run.events_issued, 4);
        assert_eq!(run.checkpoints.len(), 2);
        assert_eq!(run.checkpoints[0].shot.as_deref(), Some("shot@100"));
        let kinds: Vec<&str> = sink.log.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            kinds,
            vec![
                "press 10",
                "flush",
                "release 10",
                "press 11",
                "flush",
                "capture 100",
                "release 11",
                "flush",
                "capture 200"
            ]
        );
        // Timing discipline on an unloaded test process: the
        // whole 200 ms schedule lands well inside one frame
        // budget of error per group.
        assert!(
            run.timing.max_late_ms < 50,
            "max late {} ms",
            run.timing.max_late_ms
        );
        assert!(run.wall_ms >= 200);
    }

    #[test]
    fn scheduler_aborts_on_input_failure_and_reports_progress() {
        let (groups, checkpoints) =
            schedule_for(&[(0, 10, true), (50, 11, true), (100, 10, false)], &[100]);
        let mut sink = RecordingSink {
            fail_press_at: Some(2),
            ..Default::default()
        };
        let run = run_schedule(&groups, &checkpoints, &mut sink);
        assert!(!run.completed);
        assert_eq!(run.events_issued, 1);
        assert!(run.abort.as_deref().unwrap_or_default().contains("50 ms"));
        assert!(run.checkpoints.is_empty(), "no captures past the abort");
    }

    #[test]
    fn scheduler_records_capture_failure_and_continues() {
        let (groups, checkpoints) = schedule_for(&[(0, 10, true), (50, 10, false)], &[25, 50]);
        let mut sink = RecordingSink {
            fail_captures: true,
            ..Default::default()
        };
        let run = run_schedule(&groups, &checkpoints, &mut sink);
        assert!(run.completed);
        assert_eq!(run.events_issued, 2);
        assert_eq!(run.checkpoints.len(), 2);
        assert!(
            run.checkpoints
                .iter()
                .all(|cp| cp.error.is_some() && cp.shot.is_none())
        );
    }

    #[test]
    fn scheduler_timing_error_is_measured_not_assumed() {
        // 50 groups at 10 ms spacing: the cadence a few-ticks
        // jump window needs. Bounds are loose (a shared CI box
        // is not the proof); the seat gate carries the tight
        // numbers. What this test pins is that the measurement
        // exists and the run holds its span.
        let events: Vec<(u64, ResolvedSeqEvent)> = (0..50)
            .map(|i| {
                (
                    i * 10,
                    ResolvedSeqEvent {
                        keycode: 10,
                        press: i % 2 == 0,
                    },
                )
            })
            .collect();
        let groups = group_schedule(&events, &[]);
        let mut sink = RecordingSink::default();
        let run = run_schedule(&groups, &[], &mut sink);
        assert!(run.completed);
        assert_eq!(run.events_issued, 50);
        assert_eq!(run.timing.groups, 50);
        assert!(
            run.timing.mean_abs_err_ms < 10.0,
            "mean abs err {} ms",
            run.timing.mean_abs_err_ms
        );
        assert!(
            run.timing.max_late_ms < 100,
            "max late {} ms",
            run.timing.max_late_ms
        );
        assert!(
            run.wall_ms >= 490 && run.wall_ms < 2_000,
            "wall {}",
            run.wall_ms
        );
    }
}
