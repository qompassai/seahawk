//! The execute_code gate: pure, no I/O, no clock (ache's decide() is
//! the precedent). Same input, same decision, always.
//!
//! What the gate enforces, in order:
//! 1. size bounds on the source;
//! 2. Owner/lane policy — **default-deny**: a lane with no
//!    `execute_code` grant in the Owner's policy file cannot execute;
//! 3. lane law — a session may not run code over a live file stamped
//!    above its own content label;
//! 4. tripwires — static findings whose category the lane denies;
//! 5. for a run: the session holds the write lock, and this exact
//!    source (by sha256) was previewed in plan mode first.
//!
//! What it does NOT claim: the static scan is a tripwire, not a
//! sandbox. Python can always reach anything the Blender process can
//! (string building, getattr chains, bpy's own file operators). The
//! controls with teeth are policy, preview-before-run, the lock, and
//! the audit record of every attempt.

use std::collections::BTreeSet;

/// Largest source the gate accepts (matches the add-on's cap).
pub const CODE_BYTES_MAX: usize = 256 * 1024;

/// One static finding: a category and the needle that tripped it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct Finding {
    pub category: &'static str,
    pub needle: &'static str,
    pub line: usize,
}

/// Tripwire table: (category, needle). Categories are the policy's
/// vocabulary; `file_io` is informational by default.
const TRIPWIRES: &[(&str, &str)] = &[
    ("process", "subprocess"),
    ("process", "os.system"),
    ("process", "os.popen"),
    ("process", "os.exec"),
    ("process", "os.spawn"),
    ("process", "os.fork"),
    ("process", "pty."),
    ("network", "import socket"),
    ("network", "from socket"),
    ("network", "socket.socket"),
    ("network", "urllib"),
    ("network", "http.client"),
    ("network", "import requests"),
    ("network", "ftplib"),
    ("network", "smtplib"),
    ("network", "open_connection"),
    ("filesystem_delete", "os.remove"),
    ("filesystem_delete", "os.unlink"),
    ("filesystem_delete", "os.rmdir"),
    ("filesystem_delete", "shutil.rmtree"),
    ("filesystem_delete", ".unlink("),
    ("filesystem_delete", "orphans_purge"),
    ("dynamic_code", "eval("),
    ("dynamic_code", "exec("),
    ("dynamic_code", "__import__"),
    ("dynamic_code", "importlib"),
    ("native", "ctypes"),
    ("native", "cffi"),
    ("interpreter", "sys.modules"),
    ("interpreter", "builtins"),
    ("interpreter", "globals()"),
    ("blender_session", "quit_blender"),
    ("blender_session", "save_mainfile"),
    ("blender_session", "save_as_mainfile"),
    ("blender_session", "open_mainfile"),
    ("blender_session", "read_homefile"),
    ("blender_session", "read_factory_settings"),
    ("blender_session", "addon_install"),
    ("blender_session", "addon_enable"),
    ("file_io", "open("),
    ("file_io", "pathlib"),
];

/// Categories denied when a lane grants execution without naming its
/// own deny list. Everything except informational `file_io`.
pub const DEFAULT_DENY: &[&str] = &[
    "process",
    "network",
    "filesystem_delete",
    "dynamic_code",
    "native",
    "interpreter",
    "blender_session",
];

/// Scan source for tripwires. Each (category, needle) is reported once,
/// at its first line. Bounded by the source cap.
pub fn scan(code: &str) -> Vec<Finding> {
    let mut seen = BTreeSet::new();
    for (index, line) in code.lines().enumerate() {
        for &(category, needle) in TRIPWIRES {
            if line.contains(needle) && !seen.iter().any(|f: &Finding| f.needle == needle) {
                seen.insert(Finding {
                    category,
                    needle,
                    line: index + 1,
                });
            }
        }
    }
    seen.into_iter().collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Plan,
    Run,
}

/// A lane's grant, from the Owner's policy file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneGrant {
    pub execute_code: bool,
    pub deny: BTreeSet<String>,
    /// If set, only these content labels may execute in this lane.
    pub content_labels: Option<BTreeSet<String>>,
}

/// Everything the gate decides on, gathered by the caller.
pub struct GateInput<'a> {
    pub phase: Phase,
    pub code: &'a str,
    pub findings: &'a [Finding],
    pub origin_lane: &'a str,
    pub content_label: &'a str,
    pub live_label: Option<&'a str>,
    pub grant: Option<&'a LaneGrant>,
    pub holds_lock: bool,
    pub previewed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny { code: &'static str, reason: String },
}

impl Decision {
    pub fn is_allow(&self) -> bool {
        matches!(self, Decision::Allow)
    }
}

fn rank(label: &str) -> u8 {
    match label {
        "sfw" => 0,
        // Anything not known-sfw ranks as the restrictive label.
        _ => 1,
    }
}

fn deny(code: &'static str, reason: impl Into<String>) -> Decision {
    Decision::Deny {
        code,
        reason: reason.into(),
    }
}

/// The gate.
#[must_use]
pub fn decide(input: &GateInput<'_>) -> Decision {
    let bytes = input.code.len();
    if bytes == 0 || bytes > CODE_BYTES_MAX {
        return deny(
            "bad_params",
            format!("code must be 1..={CODE_BYTES_MAX} bytes, got {bytes}"),
        );
    }
    let Some(grant) = input.grant.filter(|g| g.execute_code) else {
        return deny(
            "policy_denied",
            format!(
                "default-deny: lane {:?} has no execute_code grant in the Owner's policy",
                input.origin_lane
            ),
        );
    };
    if let Some(labels) = &grant.content_labels {
        if !labels.contains(input.content_label) {
            return deny(
                "policy_denied",
                format!(
                    "lane {:?} grants execute_code only for content labels {:?}",
                    input.origin_lane, labels
                ),
            );
        }
    }
    if let Some(live) = input.live_label {
        if rank(live) > rank(input.content_label) {
            return deny(
                "lane_law",
                format!(
                    "the live file is stamped {live}; a {} session cannot execute over it",
                    input.content_label
                ),
            );
        }
    }
    let tripped: Vec<String> = input
        .findings
        .iter()
        .filter(|f| grant.deny.contains(f.category))
        .map(|f| format!("{} ({:?}, line {})", f.category, f.needle, f.line))
        .collect();
    if !tripped.is_empty() {
        return deny(
            "tripwire",
            format!(
                "lane {:?} denies: {}",
                input.origin_lane,
                tripped.join(", ")
            ),
        );
    }
    if input.phase == Phase::Run {
        if !input.holds_lock {
            return deny("not_holder", "acquire the write lock before running code");
        }
        if !input.previewed {
            return deny(
                "unpreviewed",
                "preview this exact source with mode=plan first (plan_id must match)",
            );
        }
    }
    Decision::Allow
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(deny: &[&str]) -> LaneGrant {
        LaneGrant {
            execute_code: true,
            deny: deny.iter().map(|s| s.to_string()).collect(),
            content_labels: None,
        }
    }

    fn input<'a>(
        code: &'a str,
        findings: &'a [Finding],
        g: Option<&'a LaneGrant>,
    ) -> GateInput<'a> {
        GateInput {
            phase: Phase::Run,
            code,
            findings,
            origin_lane: "general",
            content_label: "sfw",
            live_label: None,
            grant: g,
            holds_lock: true,
            previewed: true,
        }
    }

    // validation
    #[test]
    fn granted_clean_previewed_run_is_allowed() {
        let g = grant(DEFAULT_DENY);
        let code = "bpy.data.objects['Hero'].location.x = 1.0";
        let f = scan(code);
        assert!(f.is_empty());
        assert_eq!(decide(&input(code, &f, Some(&g))), Decision::Allow);
    }

    #[test]
    fn plan_needs_neither_lock_nor_preview() {
        let g = grant(DEFAULT_DENY);
        let mut i = input("x = 1", &[], Some(&g));
        i.phase = Phase::Plan;
        i.holds_lock = false;
        i.previewed = false;
        assert!(decide(&i).is_allow());
    }

    #[test]
    fn scan_reports_category_and_line_once() {
        let f = scan("import os\nos.system('x')\nos.system('y')\nf = open('a')");
        assert_eq!(
            f.iter().map(|f| (f.category, f.line)).collect::<Vec<_>>(),
            vec![("file_io", 4), ("process", 2)]
        );
    }

    #[test]
    fn decision_is_deterministic() {
        let g = grant(DEFAULT_DENY);
        let code = "import subprocess";
        let f = scan(code);
        assert_eq!(
            decide(&input(code, &f, Some(&g))),
            decide(&input(code, &f, Some(&g)))
        );
    }

    // adversarial
    #[test]
    fn no_policy_or_no_grant_is_default_deny() {
        let f = [];
        assert!(matches!(
            decide(&input("x=1", &f, None)),
            Decision::Deny {
                code: "policy_denied",
                ..
            }
        ));
        let mut g = grant(&[]);
        g.execute_code = false;
        assert!(matches!(
            decide(&input("x=1", &f, Some(&g))),
            Decision::Deny {
                code: "policy_denied",
                ..
            }
        ));
    }

    #[test]
    fn denied_categories_trip() {
        let g = grant(DEFAULT_DENY);
        for code in [
            "import subprocess",
            "import socket",
            "import shutil; shutil.rmtree('/')",
            "__import__('os')",
            "import ctypes",
            "bpy.ops.wm.quit_blender()",
            "bpy.ops.wm.save_as_mainfile(filepath='/x.blend')",
            "import sys; sys.modules['os']",
        ] {
            let f = scan(code);
            assert!(
                matches!(
                    decide(&input(code, &f, Some(&g))),
                    Decision::Deny {
                        code: "tripwire",
                        ..
                    }
                ),
                "{code}"
            );
        }
    }

    #[test]
    fn file_io_is_informational_by_default() {
        let g = grant(DEFAULT_DENY);
        let code = "print(open('/etc/hostname').read())";
        let f = scan(code);
        assert_eq!(f.len(), 1);
        assert!(decide(&input(code, &f, Some(&g))).is_allow());
        // node-socket and regex work is not a network or eval tripwire
        let code = "n.inputs[0].default_value = 1  # NodeSocket\nimport re; re.compile('x')";
        assert!(scan(code).is_empty(), "{:?}", scan(code));
    }

    #[test]
    fn run_requires_lock_and_preview() {
        let g = grant(&[]);
        let mut i = input("x=1", &[], Some(&g));
        i.holds_lock = false;
        assert!(matches!(
            decide(&i),
            Decision::Deny {
                code: "not_holder",
                ..
            }
        ));
        i.holds_lock = true;
        i.previewed = false;
        assert!(matches!(
            decide(&i),
            Decision::Deny {
                code: "unpreviewed",
                ..
            }
        ));
    }

    #[test]
    fn sfw_session_over_nsfw_live_file_is_lane_law() {
        let g = grant(&[]);
        let mut i = input("x=1", &[], Some(&g));
        i.live_label = Some("nsfw");
        assert!(matches!(
            decide(&i),
            Decision::Deny {
                code: "lane_law",
                ..
            }
        ));
        i.content_label = "nsfw";
        assert!(decide(&i).is_allow());
        // an unknown live label ranks restrictive
        i.content_label = "sfw";
        i.live_label = Some("mystery");
        assert!(matches!(
            decide(&i),
            Decision::Deny {
                code: "lane_law",
                ..
            }
        ));
    }

    #[test]
    fn lane_label_restriction_and_size_bounds() {
        let mut g = grant(&[]);
        g.content_labels = Some(["sfw".to_string()].into_iter().collect());
        let mut i = input("x=1", &[], Some(&g));
        i.content_label = "nsfw";
        assert!(matches!(
            decide(&i),
            Decision::Deny {
                code: "policy_denied",
                ..
            }
        ));
        let big = "x".repeat(CODE_BYTES_MAX + 1);
        let g = grant(&[]);
        assert!(matches!(
            decide(&input("", &[], Some(&g))),
            Decision::Deny {
                code: "bad_params",
                ..
            }
        ));
        assert!(matches!(
            decide(&input(&big, &[], Some(&g))),
            Decision::Deny {
                code: "bad_params",
                ..
            }
        ));
    }
}
