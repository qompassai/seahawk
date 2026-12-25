//! The S4 host-GUI provider: Seahawk's built-in downstream for
//! the operator's desktop.
//!
//! Registration is policy data only (`[[gui.apps]]` in the config,
//! parsed once at startup). For each registered application this
//! module builds two tools — `gui.<app>.observe` (read class) and
//! `gui.<app>.actuate` (actuate class) — and serves them against
//! the X11 display Seahawk runs on. There is no agent-callable
//! registration, no runtime re-registration, and no shell anywhere
//! in the path: window enumeration, focus, input injection, and
//! screenshots are X11 protocol operations (x11rb), because a
//! subprocess helper would be an execute-shaped side channel
//! around decide().
//!
//! Confinement: actuation resolves the registered application's
//! window by WM_CLASS/title match and validates every coordinate
//! against that window's rectangle before injecting anything.
//! Input cannot be aimed outside the registered window through
//! this surface. Every actuation is bracketed by screenshots
//! whose digests land in the op log (see oplog::LogExtra).

use std::fmt;
use std::sync::Arc;

use rmcp::model::{Tool, ToolAnnotations};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::model::GuiApp;
use crate::oplog::bytes_digest;
use crate::policy::codes;
use crate::vision::DisplayGeometry;

// ---------------------------------------------------------------------------
// Bounds (named, per Tiger Style: every external input is bounded
// before it is used)
// ---------------------------------------------------------------------------

/// Longest `type` payload, in characters.
pub const MAX_TYPE_TEXT_CHARS: usize = 512;
/// Longest `key` spec (e.g. `ctrl+shift+s`), in characters.
pub const MAX_KEY_SPEC_CHARS: usize = 64;
/// Largest accepted window-relative coordinate.
pub const MAX_COORDINATE: i64 = 100_000;
/// Cap on enumerated client windows per observe/actuate call.
pub const MAX_WINDOWS: usize = 512;
/// Cap on a screenshot's pixel count (8192 x 8192 worst case is
/// refused well before allocation: 16.7 Mpx here).
pub const MAX_FRAME_PIXELS: u64 = 16_777_216;
/// Settle time after an actuation before the post-action
/// screenshot, in milliseconds: long enough for the application
/// to redraw, short enough to keep the broker responsive.
pub const ACTUATION_SETTLE_MS: u64 = 150;
/// Pool/swallow cure: bound on confirming that the target window
/// actually holds the server's input focus after an actuation
/// requests it, and the poll cadence of that confirmation.
/// XTest key events are delivered to the focused window,
/// whichever it is — an actuation that cannot confirm focus on
/// its target refuses (`seahawk_focus_unconfirmed`) instead of
/// sending keys into the void and reporting ok.
pub const FOCUS_VERIFY_TIMEOUT_MS: u64 = 300;
pub const FOCUS_VERIFY_POLL_MS: u64 = 10;
/// Cap on the ancestor walk used to decide whether the focused
/// window is the target or one of its descendants (some
/// toolkits focus a child of the registered top-level window).
pub const FOCUS_ANCESTOR_MAX_HOPS: usize = 32;
/// Longest `key` hold, in milliseconds. The press and the
/// release are issued by the same actuate call (see
/// `ActuateAction::Key`), so a hold can never outlive the call
/// that started it; the cap bounds even the pathological case
/// (the broker killed mid-hold) to a key that was down for at
/// most this long. Five seconds spans ~300 poll frames at
/// 60 fps — far beyond any held movement/attack input a
/// poll-based application samples for.
pub const MAX_KEY_HOLD_MS: u64 = 5_000;
/// Most entries in one `key` chord (the array form of `keys`).
/// Four covers two-key chords with modifiers on both entries,
/// and bounds the chord's worst-case span (see
/// MAX_CHORD_DELAY_MS): the timeline's length is the maximum
/// over entries of delay + hold, never the sum, so a chord
/// blocks the serial broker barely longer than the single
/// hold it generalises.
pub const MAX_CHORD_KEYS: usize = 4;
/// Latest an entry of a `key` chord may start, in milliseconds
/// after the call begins. With MAX_KEY_HOLD_MS this caps one
/// `key` call at ~6 s of input.
pub const MAX_CHORD_DELAY_MS: u64 = 1_000;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// A typed GUI failure. `code` is one of policy::codes' GUI codes
/// (or BAD_ARGUMENTS for shape failures); the handler renders it
/// as a structured refusal exactly like downstream failures.
#[derive(Debug)]
pub struct GuiError {
    pub code: &'static str,
    pub message: String,
}

impl GuiError {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn bad_arguments(message: impl Into<String>) -> Self {
        Self::new(codes::BAD_ARGUMENTS, message)
    }

    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self::new(codes::GUI_UNAVAILABLE, message)
    }

    pub(crate) fn failed(message: impl Into<String>) -> Self {
        Self::new(codes::GUI_ACTION_FAILED, message)
    }
}

impl fmt::Display for GuiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for GuiError {}

pub(crate) type GuiResult<T> = Result<T, GuiError>;

// ---------------------------------------------------------------------------
// Actions (parsed, validated argument vocabulary)
// ---------------------------------------------------------------------------

/// Observe vocabulary: the whole read surface of one GUI app.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObserveKind {
    /// PNG screenshot of the app's window region on the root
    /// window (what an operator looking at the screen would see).
    Screenshot,
    /// The app's windows: ids, classes, titles, geometry, focus.
    Windows,
    /// Focus state: which window holds input focus, and whether
    /// it belongs to this app.
    State,
}

/// Actuate vocabulary: the whole input surface of one GUI app.
/// Anything outside this vocabulary — in particular anything
/// shaped like running a command — is refused as an unknown
/// action before any backend is touched: the actuate surface
/// cannot be talked into an execute.
#[derive(Clone, Debug, PartialEq)]
pub enum ActuateAction {
    Focus,
    Click {
        x: i32,
        y: i32,
        button: u8,
    },
    DoubleClick {
        x: i32,
        y: i32,
    },
    Key {
        /// The chord to play: one or more entries pressed and
        /// released inside this single call, as one planned
        /// timeline (see `KeyEntry` and `plan_timeline`). The
        /// scalar form of `keys` is exactly one entry.
        entries: Vec<KeyEntry>,
    },
    Type {
        text: String,
    },
    Scroll {
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
    },
    Drag {
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
    },
}

// ---------------------------------------------------------------------------
// Key specs, chord entries, and the pure timeline planner
// ---------------------------------------------------------------------------

/// Keysym values (X11 protocol constants) for the named keys
/// the `key`/`type` actions accept. ASCII printable keysyms
/// are the codepoints themselves; the table covers the named
/// specials. Keysym → keycode resolution runs through the
/// server's live keyboard mapping (the X11 backend's step),
/// so layout stays the server's business, not Seahawk's.
fn named_keysym(name: &str) -> Option<u32> {
    let keysym = match name {
        "space" => 0x0020,
        "tab" => 0xff09,
        "return" | "enter" => 0xff0d,
        "escape" | "esc" => 0xff1b,
        "backspace" => 0xff08,
        "delete" | "del" => 0xffff,
        "insert" => 0xff63,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" | "page_up" => 0xff55,
        "pagedown" | "page_down" => 0xff56,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "capslock" => 0xffe5,
        "f1" => 0xffbe,
        "f2" => 0xffbf,
        "f3" => 0xffc0,
        "f4" => 0xffc1,
        "f5" => 0xffc2,
        "f6" => 0xffc3,
        "f7" => 0xffc4,
        "f8" => 0xffc5,
        "f9" => 0xffc6,
        "f10" => 0xffc7,
        "f11" => 0xffc8,
        "f12" => 0xffc9,
        _ => {
            let mut chars = name.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c.is_ascii_graphic() => c as u32,
                _ => return None,
            }
        }
    };
    Some(keysym)
}

pub(crate) const KEYSYM_SHIFT_L: u32 = 0xffe1;
const KEYSYM_CONTROL_L: u32 = 0xffe3;
const KEYSYM_ALT_L: u32 = 0xffe9;
const KEYSYM_SUPER_L: u32 = 0xffeb;

/// The keysym of a spec's modifier word. The modifier set is
/// closed: anything else in modifier position is an argument
/// failure — this is what refuses a second independent key
/// spelled into modifier position (e.g. `Down+w`).
pub(crate) fn modifier_keysym(name: &str) -> Option<u32> {
    match name {
        "ctrl" | "control" => Some(KEYSYM_CONTROL_L),
        "shift" => Some(KEYSYM_SHIFT_L),
        "alt" | "mod1" => Some(KEYSYM_ALT_L),
        "super" | "win" | "cmd" | "meta" => Some(KEYSYM_SUPER_L),
        _ => None,
    }
}

/// The parsed grammar of one key spec, `modifier+…+main`:
/// modifier (source word, keysym) pairs in spec order, and
/// the main key's (source word, keysym). Pure — no server
/// state; resolving keysyms to this server's keycodes is the
/// X11 backend's step.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ParsedSpec {
    pub(crate) modifiers: Vec<(String, u32)>,
    pub(crate) main: (String, u32),
}

/// Parses one key spec. Unknown key names and unknown
/// modifiers are argument failures, raised here — at parse
/// time, before any backend is touched — with the same codes
/// the backend raised them with when the grammar lived there.
pub(crate) fn parse_key_spec(spec: &str) -> GuiResult<ParsedSpec> {
    let parts: Vec<&str> = spec.split('+').map(str::trim).collect();
    let (main, modifiers) = parts
        .split_last()
        .ok_or_else(|| GuiError::bad_arguments("empty key spec"))?;
    let main_keysym = named_keysym(&main.to_lowercase()).ok_or_else(|| {
        GuiError::bad_arguments(format!("unknown key name {main:?} in spec {spec:?}"))
    })?;
    let mut parsed_modifiers: Vec<(String, u32)> = Vec::with_capacity(modifiers.len());
    for modifier in modifiers {
        let lowered = modifier.to_lowercase();
        let keysym = modifier_keysym(&lowered).ok_or_else(|| {
            GuiError::bad_arguments(format!("unknown modifier {lowered:?} in key spec {spec:?}"))
        })?;
        parsed_modifiers.push(((*modifier).to_string(), keysym));
    }
    Ok(ParsedSpec {
        modifiers: parsed_modifiers,
        main: ((*main).to_string(), main_keysym),
    })
}

/// One entry of a `key` action: a key spec, how long its keys
/// stay down, and how long after the call begins it starts.
/// The scalar form of `keys` parses to exactly one entry with
/// `delay_ms` 0 — the historical single-key behaviour is the
/// degenerate case of the chord timeline (see
/// `plan_timeline`).
///
/// The hold: 0 is a tap (press and release at the same
/// instant), which a poll-based application (per-frame
/// key-state sampling) never observes; a bounded hold spans
/// real sampled instants. Press and release stay inside the
/// one call — the broker holds no cross-call key state, so
/// there is no key-down without its key-up, and the release
/// after a flushed press is unconditional (see the X11
/// backend's chord execution).
#[derive(Clone, Debug, PartialEq)]
pub struct KeyEntry {
    pub spec: String,
    pub hold_ms: u64,
    pub delay_ms: u64,
}

/// Validates one key spec's length and grammar, returning it
/// owned. Length first (the historical check), then grammar.
fn checked_key_spec(spec: &str) -> GuiResult<String> {
    if spec.is_empty() || spec.chars().count() > MAX_KEY_SPEC_CHARS {
        return Err(GuiError::bad_arguments(format!(
            "\"keys\" must be 1..={MAX_KEY_SPEC_CHARS} characters"
        )));
    }
    parse_key_spec(spec)?;
    Ok(spec.to_string())
}

/// A bounded millisecond field of a chord entry object:
/// absent = the given default; present must be an integer in
/// 0..=cap — negative, fractional, string, and over-cap
/// values are refused, never clamped (the `arg_hold_ms`
/// discipline, per entry).
fn bounded_entry_ms(
    entry: &Value,
    field: &str,
    cap: u64,
    default: u64,
    index: usize,
) -> GuiResult<u64> {
    let Some(value) = entry.get(field) else {
        return Ok(default);
    };
    let ms = value.as_i64().ok_or_else(|| {
        GuiError::bad_arguments(format!(
            "chord entry {index}: \"{field}\" must be an integer number of milliseconds"
        ))
    })?;
    if ms < 0 || ms > cap as i64 {
        return Err(GuiError::bad_arguments(format!(
            "chord entry {index}: \"{field}\" is out of bounds (0..={cap})"
        )));
    }
    Ok(ms as u64)
}

/// One chord entry: a spec string (inheriting the call's
/// top-level `hold_ms` as its hold, delay 0) or an object
/// `{keys, hold_ms?, delay_ms?}`.
fn parse_key_entry(item: &Value, index: usize, default_hold_ms: u64) -> GuiResult<KeyEntry> {
    match item {
        Value::String(spec) => Ok(KeyEntry {
            spec: checked_key_spec(spec)?,
            hold_ms: default_hold_ms,
            delay_ms: 0,
        }),
        Value::Object(_) => {
            let spec = item.get("keys").and_then(Value::as_str).ok_or_else(|| {
                GuiError::bad_arguments(format!(
                    "chord entry {index} requires a string \"keys\" spec"
                ))
            })?;
            Ok(KeyEntry {
                spec: checked_key_spec(spec)?,
                hold_ms: bounded_entry_ms(
                    item,
                    "hold_ms",
                    MAX_KEY_HOLD_MS,
                    default_hold_ms,
                    index,
                )?,
                delay_ms: bounded_entry_ms(item, "delay_ms", MAX_CHORD_DELAY_MS, 0, index)?,
            })
        }
        _ => Err(GuiError::bad_arguments(format!(
            "chord entry {index} must be a spec string or an object with a \"keys\" spec"
        ))),
    }
}

/// The `keys` argument of the `key` action: a spec string
/// (one entry) or an array of 1..=MAX_CHORD_KEYS entries.
fn parse_key_entries(args: &Value, default_hold_ms: u64) -> GuiResult<Vec<KeyEntry>> {
    let Some(raw) = args.get("keys") else {
        return Err(GuiError::bad_arguments(
            "action \"key\" requires a \"keys\" argument: a spec string or an array of chord entries",
        ));
    };
    let entries = match raw {
        Value::String(spec) => vec![KeyEntry {
            spec: checked_key_spec(spec)?,
            hold_ms: default_hold_ms,
            delay_ms: 0,
        }],
        Value::Array(items) => {
            if items.is_empty() || items.len() > MAX_CHORD_KEYS {
                return Err(GuiError::bad_arguments(format!(
                    "\"keys\" array must hold 1..={MAX_CHORD_KEYS} chord entries"
                )));
            }
            let mut entries = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                entries.push(parse_key_entry(item, index, default_hold_ms)?);
            }
            entries
        }
        _ => {
            return Err(GuiError::bad_arguments(
                "\"keys\" must be a spec string or an array of chord entries",
            ));
        }
    };
    check_chord_duplicates(&entries)?;
    Ok(entries)
}

/// Plan-time duplicate refusal: two entries that would press
/// the same key — the same main key twice, or one entry's key
/// colliding with another entry's modifier — corrupt
/// press/release bookkeeping (double-press, early release),
/// so the chord is refused before any press. The check runs
/// on keysyms, including the Shift an uppercase main keysym
/// implicitly occupies; the backend repeats it on resolved
/// keycodes, which is authoritative for layout-level aliases
/// (e.g. "a" vs "A" on the same keycode). Duplicates WITHIN
/// one entry (e.g. `ctrl+control+s`) keep the historical
/// tolerance: they press and release as listed.
fn check_chord_duplicates(entries: &[KeyEntry]) -> GuiResult<()> {
    let mut seen: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let parsed = parse_key_spec(&entry.spec)?;
        let mut keysyms: Vec<u32> = parsed.modifiers.iter().map(|(_, keysym)| *keysym).collect();
        keysyms.push(parsed.main.1);
        if (0x41..=0x5a).contains(&parsed.main.1) {
            keysyms.push(KEYSYM_SHIFT_L);
        }
        for keysym in keysyms {
            match seen.get(&keysym) {
                Some(&other) if other != index => {
                    return Err(GuiError::bad_arguments(format!(
                        "key chord entries {other} and {index} both use the same key \
                         (keysym {keysym:#x}): duplicate keys in one chord are refused"
                    )));
                }
                Some(_) => {}
                None => {
                    seen.insert(keysym, index);
                }
            }
        }
    }
    Ok(())
}

/// One chord entry after keycode resolution: the keycodes it
/// presses, in press order (modifiers first, a shifted main
/// key's Shift next, the main key last; release is the exact
/// reverse), with its timing.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedEntry {
    pub codes: Vec<u8>,
    pub hold_ms: u64,
    pub delay_ms: u64,
}

/// One press or release in a chord timeline, at `at_ms`
/// milliseconds after the call begins.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimelineEvent {
    pub at_ms: u64,
    pub keycode: u8,
    pub press: bool,
}

/// The pure chord planner: entries in, the press/release
/// timeline out. Each entry presses its keycodes at its
/// delay and releases them (reverse order) at delay + hold.
/// Events are sorted by offset with a stable sort, so events
/// at the same instant keep generation order — an entry's
/// presses precede its own releases, and a delay-0 chord's
/// presses form one cluster the executor flushes together,
/// inside a single frame interval at the server. The
/// timeline is a value: fully computed (and unit-tested)
/// before anything is pressed. Its span is max(delay + hold)
/// over entries — bounded by MAX_CHORD_DELAY_MS +
/// MAX_KEY_HOLD_MS, never the sum.
pub fn plan_timeline(entries: &[ResolvedEntry]) -> Vec<TimelineEvent> {
    let mut events: Vec<TimelineEvent> = Vec::new();
    for entry in entries {
        for &keycode in &entry.codes {
            events.push(TimelineEvent {
                at_ms: entry.delay_ms,
                keycode,
                press: true,
            });
        }
        for &keycode in entry.codes.iter().rev() {
            events.push(TimelineEvent {
                at_ms: entry.delay_ms + entry.hold_ms,
                keycode,
                press: false,
            });
        }
    }
    events.sort_by_key(|event| event.at_ms);
    events
}

impl ActuateAction {
    /// Short human description for the op log's target field.
    pub fn describe(&self) -> String {
        match self {
            Self::Focus => "focus".to_string(),
            Self::Click { x, y, button } => format!("click {x},{y} button {button}"),
            Self::DoubleClick { x, y } => format!("double_click {x},{y}"),
            Self::Key { entries } => {
                if entries.len() == 1 && entries[0].delay_ms == 0 {
                    // The degenerate case renders exactly as the
                    // pre-chord surface did, so op logs stay
                    // comparable across the change.
                    let entry = &entries[0];
                    if entry.hold_ms > 0 {
                        format!("key {} hold {}ms", entry.spec, entry.hold_ms)
                    } else {
                        format!("key {}", entry.spec)
                    }
                } else {
                    let joiner = if entries.iter().all(|entry| entry.delay_ms == 0) {
                        " + "
                    } else {
                        ", "
                    };
                    let parts: Vec<String> = entries
                        .iter()
                        .map(|entry| {
                            let mut part = entry.spec.clone();
                            if entry.delay_ms > 0 {
                                part.push_str(&format!(" @{}", entry.delay_ms));
                            }
                            if entry.hold_ms > 0 {
                                part.push_str(&format!(" hold {}ms", entry.hold_ms));
                            }
                            part
                        })
                        .collect();
                    format!("keys [{}]", parts.join(joiner))
                }
            }
            Self::Type { text } => format!("type {} chars", text.chars().count()),
            Self::Scroll { x, y, dx, dy } => format!("scroll {x},{y} dx {dx} dy {dy}"),
            Self::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
            } => format!("drag {from_x},{from_y} -> {to_x},{to_y}"),
        }
    }

    /// Window-relative points this action aims at; the backend
    /// validates each against the target window's rectangle.
    pub fn points(&self) -> Vec<(i32, i32)> {
        match self {
            Self::Focus | Self::Key { .. } | Self::Type { .. } => Vec::new(),
            Self::Click { x, y, .. } | Self::DoubleClick { x, y } | Self::Scroll { x, y, .. } => {
                vec![(*x, *y)]
            }
            Self::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
            } => vec![(*from_x, *from_y), (*to_x, *to_y)],
        }
    }
}

fn arg_i32(args: &Value, field: &str) -> GuiResult<i32> {
    let value = args
        .get(field)
        .and_then(Value::as_i64)
        .ok_or_else(|| GuiError::bad_arguments(format!("argument {field:?} must be an integer")))?;
    if !(-MAX_COORDINATE..=MAX_COORDINATE).contains(&value) {
        return Err(GuiError::bad_arguments(format!(
            "argument {field:?} is out of bounds (|v| <= {MAX_COORDINATE})"
        )));
    }
    i32::try_from(value)
        .map_err(|_| GuiError::bad_arguments(format!("argument {field:?} is out of range")))
}

fn arg_i32_default(args: &Value, field: &str, default: i32) -> GuiResult<i32> {
    if args.get(field).is_none() {
        return Ok(default);
    }
    arg_i32(args, field)
}

/// The optional `hold_ms` argument of the `key` action: a
/// non-negative integer bounded by MAX_KEY_HOLD_MS. Absent = 0
/// (a tap). Floats, strings, negatives, and over-cap values are
/// argument failures — a hold is never silently clamped,
/// because the caller asked for a duration this surface will
/// not perform, and a clamped hold would lie about the input
/// the application received.
fn arg_hold_ms(args: &Value) -> GuiResult<u64> {
    let Some(value) = args.get("hold_ms") else {
        return Ok(0);
    };
    let ms = value.as_i64().ok_or_else(|| {
        GuiError::bad_arguments("argument \"hold_ms\" must be an integer number of milliseconds")
    })?;
    if ms < 0 || ms > MAX_KEY_HOLD_MS as i64 {
        return Err(GuiError::bad_arguments(format!(
            "argument \"hold_ms\" is out of bounds (0..={MAX_KEY_HOLD_MS})"
        )));
    }
    Ok(ms as u64)
}

/// A window-relative point coordinate: non-negative (negative
/// points are meaningless inside a window and are refused at
/// parse time; the backend additionally validates against the
/// resolved window's actual rectangle).
fn arg_point(args: &Value, field: &str) -> GuiResult<i32> {
    let value = arg_i32(args, field)?;
    if value < 0 {
        return Err(GuiError::bad_arguments(format!(
            "argument {field:?} must be a non-negative window-relative coordinate"
        )));
    }
    Ok(value)
}

/// Parses and validates the observe arguments. Unknown actions
/// are refused with the GUI unknown-action code, never mapped
/// onto a default.
pub fn parse_observe(args: &Value) -> GuiResult<ObserveKind> {
    match args.get("action").and_then(Value::as_str) {
        None | Some("screenshot") => Ok(ObserveKind::Screenshot),
        Some("windows") => Ok(ObserveKind::Windows),
        Some("state") => Ok(ObserveKind::State),
        Some(other) => Err(GuiError::new(
            codes::GUI_UNKNOWN_ACTION,
            format!(
                "unknown observe action {other:?}: the vocabulary is \
                 screenshot | windows | state"
            ),
        )),
    }
}

/// Parses and validates the actuate arguments. The action
/// vocabulary is closed (see ActuateAction): a spec like
/// `run_command` or `execute` is refused as an unknown action —
/// this is the seam where an execute attempt through an actuate
/// registration dies.
pub fn parse_actuate(args: &Value) -> GuiResult<ActuateAction> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| GuiError::bad_arguments("argument \"action\" is required"))?;
    match action {
        "focus" => Ok(ActuateAction::Focus),
        "click" => {
            let button = arg_i32_default(args, "button", 1)?;
            if !(1..=3).contains(&button) {
                return Err(GuiError::bad_arguments(
                    "argument \"button\" must be 1 (left), 2 (middle), or 3 (right)",
                ));
            }
            Ok(ActuateAction::Click {
                x: arg_point(args, "x")?,
                y: arg_point(args, "y")?,
                button: u8::try_from(button).unwrap_or(1),
            })
        }
        "double_click" => Ok(ActuateAction::DoubleClick {
            x: arg_point(args, "x")?,
            y: arg_point(args, "y")?,
        }),
        "key" => {
            let default_hold_ms = arg_hold_ms(args)?;
            Ok(ActuateAction::Key {
                entries: parse_key_entries(args, default_hold_ms)?,
            })
        }
        "type" => {
            let text = args.get("text").and_then(Value::as_str).ok_or_else(|| {
                GuiError::bad_arguments("action \"type\" requires a string \"text\" argument")
            })?;
            if text.chars().count() > MAX_TYPE_TEXT_CHARS {
                return Err(GuiError::bad_arguments(format!(
                    "\"text\" is bounded at {MAX_TYPE_TEXT_CHARS} characters"
                )));
            }
            Ok(ActuateAction::Type {
                text: text.to_string(),
            })
        }
        "scroll" => Ok(ActuateAction::Scroll {
            x: arg_point(args, "x")?,
            y: arg_point(args, "y")?,
            dx: arg_i32_default(args, "dx", 0)?,
            dy: arg_i32_default(args, "dy", 0)?,
        }),
        "drag" => Ok(ActuateAction::Drag {
            from_x: arg_point(args, "from_x")?,
            from_y: arg_point(args, "from_y")?,
            to_x: arg_point(args, "to_x")?,
            to_y: arg_point(args, "to_y")?,
        }),
        other => Err(GuiError::new(
            codes::GUI_UNKNOWN_ACTION,
            format!(
                "unknown actuate action {other:?}: the vocabulary is \
                 focus | click | double_click | key | type | scroll | drag — \
                 the actuate surface has no code-execution action"
            ),
        )),
    }
}

// ---------------------------------------------------------------------------
// Outcomes
// ---------------------------------------------------------------------------

/// One screenshot: PNG bytes + dimensions. The op log records
/// only the digest and dimensions; the bytes go to the caller.
#[derive(Clone, Debug)]
pub struct Frame {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl Frame {
    pub fn digest(&self) -> String {
        bytes_digest(&self.png)
    }
}

/// One window on the display, as observed.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WindowInfo {
    /// X11 window id, decimal.
    pub id: u32,
    pub wm_class: String,
    pub instance: String,
    pub title: String,
    /// Root-relative geometry.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub focused: bool,
    /// True when this window matched the app's registration.
    pub matched: bool,
}

/// What an observe call produced.
#[derive(Debug)]
pub struct ObserveOutcome {
    /// Set for screenshots (and included in the op log by digest).
    pub frame: Option<Frame>,
    /// Structured payload returned to the caller.
    pub payload: Value,
    /// Op-log target description (window identity for screenshots).
    pub target: Option<String>,
}

/// What an actuate call produced: the bracketing frames plus a
/// detail payload. `post` is None only when the post-action
/// screenshot itself failed; the action still happened and the
/// detail payload says so.
#[derive(Debug)]
pub struct ActuateOutcome {
    pub pre: Frame,
    pub post: Option<Frame>,
    pub target: String,
    pub detail: Value,
}

/// What one sequence checkpoint produced: the captured frame,
/// or the capture error that stands in its place (a failed
/// checkpoint never aborts the run — see the `sequence`
/// module). The server registers each present frame in the
/// freshness ledger, in order, between the bracketing frames.
#[derive(Debug)]
pub struct CheckpointOutcome {
    pub label: Option<String>,
    pub at_ms: u64,
    pub captured_at_ms: Option<u64>,
    pub frame: Option<Frame>,
    pub error: Option<String>,
}

/// What a sequence call produced: the bracketing frames, the
/// checkpoint frames, and the completion report as the detail
/// payload. An aborted run still returns an outcome — the
/// input that landed is a fact the op log must hold, and the
/// detail payload names the abort.
#[derive(Debug)]
pub struct SequenceOutcome {
    pub pre: Frame,
    pub post: Option<Frame>,
    pub target: String,
    pub detail: Value,
    pub checkpoints: Vec<CheckpointOutcome>,
}

// ---------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------

/// One S5 capture: a screenshot plus the window rectangle and
/// the display geometry in force when it was taken — the unit
/// the vision layer stores and grounds against.
#[derive(Clone, Debug)]
pub struct Capture {
    pub frame: Frame,
    pub window: WindowInfo,
    pub geometry: DisplayGeometry,
}

/// The GUI driver. One implementation ships (X11); tests use a
/// fake. All methods block and are called from `spawn_blocking`.
pub trait GuiBackend: Send + Sync {
    fn observe(&self, app: &GuiApp, kind: ObserveKind) -> GuiResult<ObserveOutcome>;
    fn actuate(&self, app: &GuiApp, action: &ActuateAction) -> GuiResult<ActuateOutcome>;

    /// Executes one validated timed sequence (see the
    /// `sequence` module). Backends that cannot run sequences
    /// fail unavailable; the X11 backend implements it.
    fn sequence(
        &self,
        app: &GuiApp,
        plan: &crate::sequence::SequenceSpec,
    ) -> GuiResult<SequenceOutcome> {
        let _ = (app, plan);
        Err(GuiError::unavailable(
            "this GUI backend cannot run timed sequences",
        ))
    }

    /// The geometry of the display this backend drives (S5).
    /// Backends that cannot report it fail unavailable.
    fn display_geometry(&self) -> GuiResult<DisplayGeometry> {
        Err(GuiError::unavailable(
            "this GUI backend cannot report display geometry",
        ))
    }

    /// One capture (frame + target window + geometry). The
    /// default composition reuses the S4 observe surface; the
    /// window list and the screenshot resolve the same target
    /// through the same matching rules.
    fn capture(&self, app: &GuiApp) -> GuiResult<Capture> {
        let listing = self.observe(app, ObserveKind::Windows)?;
        let windows: Vec<WindowInfo> = listing
            .payload
            .get("windows")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| GuiError::failed(format!("window list payload is malformed: {e}")))?
            .unwrap_or_default();
        let matched: Vec<&WindowInfo> = windows.iter().filter(|w| w.matched).collect();
        let Some(target) = pick_target(&matched) else {
            return Err(GuiError::new(
                codes::GUI_NO_WINDOW,
                format!(
                    "no window of {} ({}) is present on the display",
                    app.display_name, app.name
                ),
            ));
        };
        let target = target.clone();
        let shot = self.observe(app, ObserveKind::Screenshot)?;
        let frame = shot
            .frame
            .ok_or_else(|| GuiError::failed("screenshot observe returned no frame"))?;
        let geometry = self.display_geometry()?;
        Ok(Capture {
            frame,
            window: target,
            geometry,
        })
    }
}

/// The S4 provider facade: parses arguments, then drives the
/// backend. The server wraps it with decide() and the op log.
pub struct Gui {
    backend: Box<dyn GuiBackend>,
}

impl Gui {
    /// The production provider: X11, display from `$DISPLAY`.
    pub fn x11() -> Self {
        Self {
            backend: Box::new(X11Backend { display: None }),
        }
    }

    pub fn with_backend(backend: Box<dyn GuiBackend>) -> Self {
        Self { backend }
    }

    pub fn observe(&self, app: &GuiApp, args: &Value) -> GuiResult<ObserveOutcome> {
        let kind = parse_observe(args)?;
        self.backend.observe(app, kind)
    }

    pub fn actuate(&self, app: &GuiApp, args: &Value) -> GuiResult<ActuateOutcome> {
        let action = parse_actuate(args)?;
        self.backend.actuate(app, &action)
    }

    /// One timed sequence: the arguments parse and validate
    /// in full (the `sequence` module) before the backend is
    /// touched, so a refused timeline delivers zero input.
    pub fn sequence(&self, app: &GuiApp, args: &Value) -> GuiResult<SequenceOutcome> {
        let plan = crate::sequence::parse_sequence(args)?;
        self.backend.sequence(app, &plan)
    }

    /// S5: one capture (frame + window + display geometry).
    pub fn capture(&self, app: &GuiApp) -> GuiResult<Capture> {
        self.backend.capture(app)
    }

    /// S5: the display geometry of the provider's display.
    pub fn display_geometry(&self) -> GuiResult<DisplayGeometry> {
        self.backend.display_geometry()
    }
}

// ---------------------------------------------------------------------------
// Tool definitions
// ---------------------------------------------------------------------------

fn observe_schema() -> Map<String, Value> {
    let mut props = Map::new();
    props.insert(
        "action".to_string(),
        json!({
            "type": "string",
            "enum": ["screenshot", "windows", "state"],
            "description": "screenshot (default): PNG of the app's window region. windows: the app's window list. state: focus state."
        }),
    );
    props.insert(
        "require_fresh".to_string(),
        json!({
            "type": "boolean",
            "description": "Freshness demand (screenshot only): poll captures until the frame differs from the last frame the broker served for this app, or fail seahawk_stale_frame at the fresh_deadline_ms deadline. Use after an actuation when a repeated frame would be mistaken for current state."
        }),
    );
    props.insert(
        "must_differ_from".to_string(),
        json!({
            "type": "string",
            "description": "Freshness demand (screenshot only): like require_fresh, but the served frame must differ from this digest."
        }),
    );
    props.insert(
        "fresh_deadline_ms".to_string(),
        json!({
            "type": "integer",
            "description": "Bound for a freshness demand, 0..=10000 ms (default 2000)."
        }),
    );
    let mut schema = Map::new();
    schema.insert("type".to_string(), json!("object"));
    schema.insert("properties".to_string(), Value::Object(props));
    schema
}

fn actuate_schema() -> Map<String, Value> {
    let mut props = Map::new();
    props.insert(
        "action".to_string(),
        json!({
            "type": "string",
            "enum": ["focus", "click", "double_click", "key", "type", "scroll", "drag"],
            "description": "The input action. The vocabulary is closed: there is no run/execute action."
        }),
    );
    props.insert(
        "x".to_string(),
        json!({"type": "integer", "description": "Window-relative x for click / double_click / scroll."}),
    );
    props.insert(
        "y".to_string(),
        json!({"type": "integer", "description": "Window-relative y for click / double_click / scroll."}),
    );
    props.insert(
        "button".to_string(),
        json!({"type": "integer", "enum": [1, 2, 3], "description": "Mouse button for click (default 1)."}),
    );
    props.insert(
        "keys".to_string(),
        json!({
            "description": "For key: a key spec like \"Return\", \"Escape\", \"ctrl+s\", \"alt+F4\" — or an array of 1..=4 chord entries played together inside the one call: each entry a spec string, or {\"keys\": spec, \"hold_ms\": ms, \"delay_ms\": ms} with its own hold (0..=5000) and start delay (0..=1000). Entries pressed at the same delay land in the same frame; duplicate keys across entries are refused. Every press and release happens inside the call, so a chord cannot outlive it.",
            "anyOf": [
                {"type": "string"},
                {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_CHORD_KEYS,
                    "items": {
                        "anyOf": [
                            {"type": "string"},
                            {
                                "type": "object",
                                "properties": {
                                    "keys": {"type": "string"},
                                    "hold_ms": {"type": "integer", "minimum": 0, "maximum": MAX_KEY_HOLD_MS},
                                    "delay_ms": {"type": "integer", "minimum": 0, "maximum": MAX_CHORD_DELAY_MS}
                                },
                                "required": ["keys"]
                            }
                        ]
                    }
                }
            ]
        }),
    );
    props.insert(
        "hold_ms".to_string(),
        json!({"type": "integer", "minimum": 0, "maximum": MAX_KEY_HOLD_MS, "description": "For key: milliseconds the key stays down between press and release (default 0 = a tap); for a chord (array \"keys\") it is the default hold for entries that do not specify their own. Poll-based applications that sample key state per frame only ever see a hold; press and release are issued by the same call, so a hold cannot outlive it."}),
    );
    props.insert(
        "text".to_string(),
        json!({"type": "string", "description": "For type: text to enter (bounded, see server limits)."}),
    );
    props.insert(
        "dx".to_string(),
        json!({"type": "integer", "description": "For scroll: horizontal steps (default 0)."}),
    );
    props.insert(
        "dy".to_string(),
        json!({"type": "integer", "description": "For scroll: vertical steps (default 0; positive scrolls down)."}),
    );
    for field in ["from_x", "from_y", "to_x", "to_y"] {
        props.insert(
            field.to_string(),
            json!({"type": "integer", "description": "For drag: window-relative endpoints."}),
        );
    }
    let mut schema = Map::new();
    schema.insert("type".to_string(), json!("object"));
    schema.insert("properties".to_string(), Value::Object(props));
    schema
}

fn sequence_schema() -> Map<String, Value> {
    let mut props = Map::new();
    props.insert(
        "events".to_string(),
        json!({
            "type": "array",
            "minItems": 1,
            "maxItems": crate::sequence::MAX_SEQ_EVENTS,
            "description": "The input timeline, in non-decreasing at_ms order. Each entry: {at_ms, key, action: \"down\"|\"up\"} or {at_ms, key, hold_ms} (press at at_ms, release at at_ms + hold_ms). \"key\" is a key spec (\"right\", \"shift+a\"); a spec that is a single modifier word (\"shift\") names that modifier key itself, so it can be held across other events. Bounds: at_ms and hold_ms within 0..=600000, expanded events at most 8192. A key cannot go down while down, nor up while up; keys still down at the end are released and named in the report.",
            "items": {
                "type": "object",
                "properties": {
                    "at_ms": {"type": "integer", "minimum": 0, "maximum": crate::sequence::MAX_SEQ_DURATION_MS},
                    "key": {"type": "string"},
                    "action": {"type": "string", "enum": ["down", "up"]},
                    "hold_ms": {"type": "integer", "minimum": 0, "maximum": crate::sequence::MAX_SEQ_DURATION_MS}
                },
                "required": ["at_ms", "key"]
            }
        }),
    );
    props.insert(
        "checkpoints".to_string(),
        json!({
            "type": "array",
            "maxItems": crate::sequence::MAX_SEQ_CHECKPOINTS,
            "description": "Capture points: {at_ms, label?}, in non-decreasing at_ms order. At each offset — after that offset's events are issued — the broker screenshots the window; the result carries each frame's digest with freshness evidence, in order. At most 128.",
            "items": {
                "type": "object",
                "properties": {
                    "at_ms": {"type": "integer", "minimum": 0, "maximum": crate::sequence::MAX_SEQ_DURATION_MS},
                    "label": {"type": "string"}
                },
                "required": ["at_ms"]
            }
        }),
    );
    let mut schema = Map::new();
    schema.insert("type".to_string(), json!("object"));
    schema.insert("properties".to_string(), Value::Object(props));
    schema.insert("required".to_string(), json!(["events"]));
    schema
}

/// The tools one registration contributes.
pub fn gui_tools(app: &GuiApp) -> Vec<Tool> {
    let observe = Tool::new(
        app.observe_tool(),
        format!(
            "Observe {}'s GUI (read-class): screenshot of its window, its window \
             list, or focus state. The application is registered in Seahawk \
             policy; observation passes under the agent token.",
            app.display_name
        ),
        Arc::new(observe_schema()),
    )
    .with_annotations(
        ToolAnnotations::new()
            .read_only(true)
            .destructive(false)
            .idempotent(true)
            .open_world(false),
    );
    let actuate = Tool::new(
        app.actuate_tool(),
        format!(
            "[actuate-class: default-deny — requires policy enablement \
             (policy.actuate_enabled) and a per-call operator token] Drive {}'s \
             GUI: focus, click, key, type, scroll, drag, confined to the \
             registered window's rectangle. Every action is op-logged with \
             pre/post screenshot digests. Caution: input into an application \
             that hosts scripting can compose into code execution through the \
             UI — treat enablement with execute-class gravity.",
            app.display_name
        ),
        Arc::new(actuate_schema()),
    )
    .with_annotations(
        ToolAnnotations::new()
            .read_only(false)
            .destructive(true)
            .idempotent(false)
            .open_world(false),
    );
    let sequence = Tool::new(
        app.sequence_tool(),
        format!(
            "[actuate-class: default-deny — requires policy enablement \
             (policy.actuate_enabled) and a per-call operator token] Run a \
             timed input sequence against {}'s GUI: submit the whole \
             timeline once (key down/up events at millisecond offsets, \
             holds, chords) and the broker executes it server-side on a \
             monotonic deadline schedule, capturing digest checkpoints at \
             the offsets you name. For real-time input a per-command \
             cadence cannot time. The result is the completion report: \
             per-checkpoint digests with freshness evidence, measured \
             scheduling error, and any keys released at the end. Bounded \
             (8192 events, 600000 ms, 128 checkpoints); an invalid \
             timeline is refused before any input is delivered.",
            app.display_name
        ),
        Arc::new(sequence_schema()),
    )
    .with_annotations(
        ToolAnnotations::new()
            .read_only(false)
            .destructive(true)
            .idempotent(false)
            .open_world(false),
    );
    vec![observe, actuate, sequence]
}

// ---------------------------------------------------------------------------
// Window matching (pure; unit-tested)
// ---------------------------------------------------------------------------

/// Whether a window belongs to a registered app: any match string
/// equal (case-insensitive) to the window's WM_CLASS or instance,
/// or a case-insensitive substring of its title.
pub fn window_matches(app: &GuiApp, window: &WindowInfo) -> bool {
    app.window_match.iter().any(|matcher| {
        let matcher = matcher.to_lowercase();
        window.wm_class.to_lowercase() == matcher
            || window.instance.to_lowercase() == matcher
            || window.title.to_lowercase().contains(&matcher)
    })
}

/// Picks the actuation target from the matched windows: the
/// focused one if any, else the first in enumeration order.
pub fn pick_target<'a>(matched: &[&'a WindowInfo]) -> Option<&'a WindowInfo> {
    matched
        .iter()
        .find(|w| w.focused)
        .copied()
        .or_else(|| matched.first().copied())
}

// ---------------------------------------------------------------------------
// X11 backend
// ---------------------------------------------------------------------------

/// Whether the server's current input focus (`focus`, with
/// `ancestors` = its parent chain, nearest first) amounts to
/// delivery assurance for key events aimed at `target`: the
/// focus is the target itself, or a descendant of it (some
/// toolkits focus a child of the registered top-level window).
/// The special focus values 0 (None) and 1 (PointerRoot) never
/// confirm: under PointerRoot, delivery follows the pointer,
/// which an actuation does not control.
pub(crate) fn focus_confirmed(focus: u32, target: u32, ancestors: &[u32]) -> bool {
    if focus == 0 || focus == 1 {
        return false;
    }
    focus == target || ancestors.contains(&target)
}

mod x11 {
    use super::*;
    use std::time::Duration;

    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        AtomEnum, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ButtonPressEvent, ButtonReleaseEvent,
        CLIENT_MESSAGE_EVENT, ClientMessageData, ClientMessageEvent, ConnectionExt as _, EventMask,
        GetGeometryReply, ImageFormat, InputFocus, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
        KeyPressEvent, KeyReleaseEvent, MotionNotifyEvent, PropMode, Time,
    };
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    type Conn = RustConnection;

    pub struct X11Backend {
        /// Display name override; None = `$DISPLAY`.
        pub display: Option<String>,
    }

    /// Resolves one key spec to the keycodes it presses, in
    /// press order: modifiers first, then a shifted main key's
    /// Shift, then the main key (release is the exact reverse)
    /// — the wrap `press_keysym` has always given a spec. An
    /// unresolvable spec fails here; for a chord, EVERY entry
    /// is resolved before the first press, so a bad entry
    /// refuses the call with zero input delivered (no partial
    /// chords).
    fn resolve_spec_codes(
        keymap: &std::collections::HashMap<u32, (u8, bool)>,
        spec: &str,
    ) -> GuiResult<Vec<u8>> {
        let parsed = parse_key_spec(spec)?;
        let mut codes: Vec<u8> = Vec::new();
        for (word, keysym) in &parsed.modifiers {
            let code = keymap.get(keysym).map(|(code, _)| *code).ok_or_else(|| {
                GuiError::failed(format!("modifier {word} is unmapped on this server"))
            })?;
            codes.push(code);
        }
        let (main_word, main_keysym) = &parsed.main;
        let &(main_code, shifted) = keymap.get(main_keysym).ok_or_else(|| {
            GuiError::failed(format!(
                "key {main_word:?} is unmapped on this server's keyboard layout"
            ))
        })?;
        if shifted && let Some((shift, _)) = keymap.get(&KEYSYM_SHIFT_L) {
            codes.push(*shift);
        }
        codes.push(main_code);
        Ok(codes)
    }

    /// Resolves one sequence event's spec to its keycodes.
    /// Identical to a chord entry's resolution, plus the
    /// sequence grammar's one extension: a spec that is a
    /// single modifier word names that modifier key itself
    /// (see the `sequence` module), so it resolves to the
    /// modifier's own keycode.
    fn resolve_seq_spec_codes(
        keymap: &std::collections::HashMap<u32, (u8, bool)>,
        spec: &str,
    ) -> GuiResult<Vec<u8>> {
        let trimmed = spec.trim();
        if !trimmed.contains('+')
            && let Some(keysym) = modifier_keysym(&trimmed.to_lowercase())
        {
            let code = keymap.get(&keysym).map(|(code, _)| *code).ok_or_else(|| {
                GuiError::failed(format!("modifier {trimmed:?} is unmapped on this server"))
            })?;
            return Ok(vec![code]);
        }
        resolve_spec_codes(keymap, spec)
    }

    /// The keys one chord execution currently has down, with
    /// the release-all discipline the fail-safe rests on.
    /// Every code is recorded BEFORE its press is issued — a
    /// release for a key that never landed is a server no-op,
    /// while a press that landed unrecorded would be a stuck
    /// key — and `release_all` attempts every outstanding
    /// release in reverse press order, then flushes. Drop runs
    /// it too, so panic unwind is covered: there is no path
    /// out of a chord that skips it while the process lives.
    struct PressedKeys<'a> {
        session: &'a Session,
        codes: Vec<u8>,
    }

    impl<'a> PressedKeys<'a> {
        fn new(session: &'a Session) -> Self {
            Self {
                session,
                codes: Vec::new(),
            }
        }

        fn press(&mut self, keycode: u8) -> GuiResult<()> {
            self.codes.push(keycode);
            self.session.fake_key(true, keycode)
        }

        fn release(&mut self, keycode: u8) -> GuiResult<()> {
            let result = self.session.fake_key(false, keycode);
            if let Some(position) = self.codes.iter().position(|&code| code == keycode) {
                self.codes.remove(position);
            }
            result
        }

        fn release_all(&mut self) -> GuiResult<()> {
            let mut outcome: GuiResult<()> = Ok(());
            for &code in self.codes.iter().rev() {
                if let Err(error) = self.session.fake_key(false, code)
                    && outcome.is_ok()
                {
                    outcome = Err(error);
                }
            }
            self.codes.clear();
            let flushed = self
                .session
                .conn
                .flush()
                .map_err(|e| GuiError::failed(format!("flush after key chord: {e}")));
            outcome.and(flushed)
        }
    }

    impl Drop for PressedKeys<'_> {
        fn drop(&mut self) {
            if !self.codes.is_empty() {
                let _ = self.release_all();
            }
        }
    }

    /// The sequence executor's sink over one session: presses
    /// and releases go through the call's PressedKeys guard
    /// (so its release-all discipline covers aborts and
    /// trailing downs), flushes go to the connection, and a
    /// checkpoint is a screenshot of the target window.
    struct X11SeqSink<'s, 'g> {
        guard: &'g mut PressedKeys<'s>,
        target: &'s WindowInfo,
    }

    impl crate::sequence::SeqSink for X11SeqSink<'_, '_> {
        type Shot = Frame;

        fn press(&mut self, keycode: u8) -> Result<(), String> {
            self.guard.press(keycode).map_err(|e| e.message)
        }

        fn release(&mut self, keycode: u8) -> Result<(), String> {
            self.guard.release(keycode).map_err(|e| e.message)
        }

        fn flush(&mut self) -> Result<(), String> {
            self.guard
                .session
                .conn
                .flush()
                .map_err(|e| format!("flush during sequence: {e}"))
        }

        fn capture(
            &mut self,
            _checkpoint: &crate::sequence::CheckpointSpec,
        ) -> Result<Frame, String> {
            self.guard
                .session
                .screenshot(self.target)
                .map_err(|e| e.message)
        }
    }

    struct Session {
        conn: Conn,
        root: u32,
    }

    impl X11Backend {
        /// The display name in force: the override, else `$DISPLAY`.
        fn display_name(&self) -> Option<String> {
            self.display
                .clone()
                .or_else(|| std::env::var("DISPLAY").ok())
                .filter(|d| !d.is_empty())
        }

        fn connect(&self) -> GuiResult<Session> {
            let Some(display) = self.display_name() else {
                return Err(GuiError::unavailable(
                    "no X11 display is configured (DISPLAY is unset): the GUI \
                     provider can only run where Seahawk itself has a display",
                ));
            };
            let (conn, screen_num) = RustConnection::connect(Some(&display)).map_err(|e| {
                GuiError::unavailable(format!("cannot connect to X11 display {display}: {e}"))
            })?;
            let root = conn.setup().roots[screen_num].root;
            Ok(Session { conn, root })
        }
    }

    impl Session {
        fn atom(&self, name: &str) -> GuiResult<u32> {
            self.conn
                .intern_atom(false, name.as_bytes())
                .map_err(|e| GuiError::failed(format!("intern_atom {name}: {e}")))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| GuiError::failed(format!("intern_atom {name} reply: {e}")))
        }

        fn property_string(&self, window: u32, property: u32, type_: u32) -> GuiResult<String> {
            let reply = self
                .conn
                .get_property(false, window, property, type_, 0, 1024)
                .map_err(|e| GuiError::failed(format!("get_property: {e}")))?
                .reply()
                .map_err(|e| GuiError::failed(format!("get_property reply: {e}")))?;
            Ok(String::from_utf8_lossy(&reply.value).into_owned())
        }

        /// All client windows (EWMH list), with class/title/
        /// geometry/focus filled in. Windows that vanish mid-walk
        /// are skipped, never fatal.
        fn windows(&self) -> GuiResult<Vec<WindowInfo>> {
            let client_list = self.atom("_NET_CLIENT_LIST")?;
            let reply = self
                .conn
                .get_property(
                    false,
                    self.root,
                    client_list,
                    u32::from(AtomEnum::WINDOW),
                    0,
                    u32::MAX,
                )
                .map_err(|e| GuiError::failed(format!("get _NET_CLIENT_LIST: {e}")))?
                .reply()
                .map_err(|e| GuiError::failed(format!("get _NET_CLIENT_LIST reply: {e}")))?;
            let ids: Vec<u32> = reply
                .value32()
                .map(|iter| iter.take(MAX_WINDOWS).collect())
                .unwrap_or_default();
            let focus = self
                .conn
                .get_input_focus()
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.focus)
                .unwrap_or(0);
            let wm_name = self.atom("_NET_WM_NAME")?;
            let utf8 = self.atom("UTF8_STRING")?;
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                let Ok(geometry) = self
                    .conn
                    .get_geometry(id)
                    .map_err(|_| ())
                    .and_then(|c| c.reply().map_err(|_| ()))
                else {
                    continue;
                };
                let (origin_x, origin_y) = self
                    .conn
                    .translate_coordinates(id, self.root, 0, 0)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| (i32::from(r.dst_x), i32::from(r.dst_y)))
                    .unwrap_or((i32::from(geometry.x), i32::from(geometry.y)));
                let class_raw = self
                    .property_string(
                        id,
                        u32::from(AtomEnum::WM_CLASS),
                        u32::from(AtomEnum::STRING),
                    )
                    .unwrap_or_default();
                let mut parts = class_raw.split('\0');
                let instance = parts.next().unwrap_or("").to_string();
                let wm_class = parts.next().unwrap_or("").to_string();
                let mut title = self.property_string(id, wm_name, utf8).unwrap_or_default();
                if title.is_empty() {
                    title = self
                        .property_string(
                            id,
                            u32::from(AtomEnum::WM_NAME),
                            u32::from(AtomEnum::STRING),
                        )
                        .unwrap_or_default();
                }
                out.push(WindowInfo {
                    id,
                    wm_class,
                    instance,
                    title: title.trim_matches('\0').to_string(),
                    x: origin_x,
                    y: origin_y,
                    width: u32::from(geometry.width),
                    height: u32::from(geometry.height),
                    focused: id == focus,
                    matched: false,
                });
            }
            Ok(out)
        }

        fn resolve(&self, app: &GuiApp) -> GuiResult<(Vec<WindowInfo>, WindowInfo)> {
            let all = self.windows()?;
            let mut windows: Vec<WindowInfo> = all
                .into_iter()
                .map(|mut w| {
                    w.matched = window_matches(app, &w);
                    w
                })
                .collect();
            let matched: Vec<&WindowInfo> = windows.iter().filter(|w| w.matched).collect();
            let Some(target) = pick_target(&matched) else {
                return Err(GuiError::new(
                    codes::GUI_NO_WINDOW,
                    format!(
                        "no window of {} ({}) is present on the display: match {:?}",
                        app.display_name, app.name, app.window_match
                    ),
                ));
            };
            let target = target.clone();
            windows.retain(|w| w.matched);
            Ok((windows, target))
        }

        /// Root-window crop over the target window's rectangle:
        /// what an operator sees of that window, occlusions and
        /// all. Bounds are checked against the frame budget before
        /// the (potentially large) GetImage reply is requested.
        fn screenshot(&self, window: &WindowInfo) -> GuiResult<Frame> {
            if u64::from(window.width) * u64::from(window.height) > MAX_FRAME_PIXELS {
                return Err(GuiError::failed(format!(
                    "window {}x{} exceeds the {MAX_FRAME_PIXELS}-pixel frame budget",
                    window.width, window.height
                )));
            }
            let reply = self
                .conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    self.root,
                    window.x as i16,
                    window.y as i16,
                    u16::try_from(window.width).unwrap_or(u16::MAX),
                    u16::try_from(window.height).unwrap_or(u16::MAX),
                    u32::MAX,
                )
                .map_err(|e| GuiError::failed(format!("get_image: {e}")))?
                .reply()
                .map_err(|e| GuiError::failed(format!("get_image reply: {e}")))?;
            frame_from_zpixmap(&reply, window.width, window.height)
        }

        fn focus_window(&self, window: &WindowInfo) -> GuiResult<()> {
            let active = self.atom("_NET_ACTIVE_WINDOW")?;
            let message = ClientMessageEvent {
                response_type: CLIENT_MESSAGE_EVENT,
                format: 32,
                sequence: 0,
                window: window.id,
                type_: active,
                data: ClientMessageData::from([1u32, 0, 0, 0, 0]),
            };
            self.conn
                .send_event(
                    false,
                    self.root,
                    EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                    message,
                )
                .map_err(|e| GuiError::failed(format!("send _NET_ACTIVE_WINDOW: {e}")))?;
            self.conn
                .set_input_focus(InputFocus::PARENT, window.id, Time::CURRENT_TIME)
                .map_err(|e| GuiError::failed(format!("set_input_focus: {e}")))?;
            self.conn
                .flush()
                .map_err(|e| GuiError::failed(format!("flush after focus: {e}")))?;
            Ok(())
        }

        /// focus_window, verified: after requesting focus, poll
        /// the server's actual input focus until it is the target
        /// window (or a descendant of it) or the bounded deadline
        /// passes. The pre-0.7.0 path requested focus and sent
        /// keys immediately: XTest key events go to whatever
        /// window holds the server's focus at that instant, so a
        /// focus request a window manager had not yet honoured —
        /// or focus sitting on another window entirely — delivered
        /// the keys elsewhere (or nowhere) while the actuation
        /// still reported ok: the press-swallow shape. An
        /// actuation whose delivery cannot be assured now refuses
        /// with `seahawk_focus_unconfirmed` BEFORE any key is
        /// sent. (What no broker can assure is the target's own
        /// handling of a delivered key; effect verification is
        /// `gui.act_verified`'s contract, not actuate's.)
        fn focus_window_verified(&self, window: &WindowInfo) -> GuiResult<()> {
            self.focus_window(window)?;
            let deadline =
                std::time::Instant::now() + Duration::from_millis(FOCUS_VERIFY_TIMEOUT_MS);
            loop {
                if self.focus_on_target(window)? {
                    return Ok(());
                }
                if std::time::Instant::now() >= deadline {
                    return Err(GuiError::new(
                        codes::FOCUS_UNCONFIRMED,
                        format!(
                            "input focus did not settle on {}'s window {} within \
                             {FOCUS_VERIFY_TIMEOUT_MS} ms: synthetic key events are \
                             delivered to the focused window, so the actuation was \
                             refused before any key was sent",
                            window.title, window.id
                        ),
                    ));
                }
                std::thread::sleep(Duration::from_millis(FOCUS_VERIFY_POLL_MS));
            }
        }

        /// One read of the server's input focus, decided against
        /// the target window (itself or a descendant). Used to
        /// bracket a key actuation: confirmed before the first
        /// key is sent, and re-read immediately after the last
        /// one — a focus thief that steals the window mid-send
        /// (the war-fixture case: a competing client re-taking
        /// focus every millisecond) is caught by the closing
        /// bracket even though it moved too fast for the opening
        /// poll, and the actuation is reported failed rather
        /// than ok. The residual the brackets cannot exclude is
        /// a thief that steals AND restores focus to the target
        /// inside the send itself; X offers no atomic
        /// focus-and-send, so that residue is inherent to the
        /// protocol, not to this broker.
        fn focus_on_target(&self, window: &WindowInfo) -> GuiResult<bool> {
            let focus = self
                .conn
                .get_input_focus()
                .map_err(|e| GuiError::failed(format!("get_input_focus: {e}")))?
                .reply()
                .map_err(|e| GuiError::failed(format!("get_input_focus reply: {e}")))?
                .focus;
            let ancestors = if focus == window.id || focus == 0 || focus == 1 {
                Vec::new()
            } else {
                self.focus_ancestors(focus)
            };
            Ok(focus_confirmed(focus, window.id, &ancestors))
        }

        /// The parent chain of `window`, nearest first, walked
        /// with query_tree and bounded by
        /// FOCUS_ANCESTOR_MAX_HOPS. A window that dies mid-walk
        /// truncates the chain (the caller's next poll re-reads
        /// the focus, which the server will have reverted).
        fn focus_ancestors(&self, window: u32) -> Vec<u32> {
            let mut chain = Vec::new();
            let mut current = window;
            for _ in 0..FOCUS_ANCESTOR_MAX_HOPS {
                let Ok(cookie) = self.conn.query_tree(current) else {
                    break;
                };
                let Ok(tree) = cookie.reply() else { break };
                if tree.parent == 0 {
                    break;
                }
                chain.push(tree.parent);
                if tree.parent == tree.root {
                    break;
                }
                current = tree.parent;
            }
            chain
        }

        fn warp(&self, root_x: i32, root_y: i32) -> GuiResult<()> {
            self.conn
                .warp_pointer(
                    x11rb::NONE,
                    self.root,
                    0,
                    0,
                    0,
                    0,
                    i16::try_from(root_x).unwrap_or(i16::MAX),
                    i16::try_from(root_y).unwrap_or(i16::MAX),
                )
                .map_err(|e| GuiError::failed(format!("warp_pointer: {e}")))?;
            Ok(())
        }

        fn fake_button(&self, press: bool, button: u8, root_x: i32, root_y: i32) -> GuiResult<()> {
            self.conn
                .xtest_fake_input(
                    if press {
                        BUTTON_PRESS_EVENT
                    } else {
                        BUTTON_RELEASE_EVENT
                    },
                    button,
                    0, // CURRENT_TIME
                    self.root,
                    i16::try_from(root_x).unwrap_or(i16::MAX),
                    i16::try_from(root_y).unwrap_or(i16::MAX),
                    0,
                )
                .map_err(|e| GuiError::failed(format!("fake_input button: {e}")))?;
            Ok(())
        }

        fn fake_key(&self, press: bool, keycode: u8) -> GuiResult<()> {
            self.conn
                .xtest_fake_input(
                    if press {
                        KEY_PRESS_EVENT
                    } else {
                        KEY_RELEASE_EVENT
                    },
                    keycode,
                    0, // CURRENT_TIME
                    self.root,
                    0,
                    0,
                    0,
                )
                .map_err(|e| GuiError::failed(format!("fake_input key: {e}")))?;
            Ok(())
        }

        /// The server's live keysym → (keycode, needs_shift) map,
        /// from its keyboard mapping (level 0 = plain, level 1 =
        /// shifted). First mapping wins, matching how the server
        /// itself resolves unshifted keys first.
        fn keymap(&self) -> GuiResult<std::collections::HashMap<u32, (u8, bool)>> {
            let setup = self.conn.setup();
            let first = setup.min_keycode;
            let count = setup.max_keycode - first + 1;
            let reply = self
                .conn
                .get_keyboard_mapping(first, count)
                .map_err(|e| GuiError::failed(format!("get_keyboard_mapping: {e}")))?
                .reply()
                .map_err(|e| GuiError::failed(format!("get_keyboard_mapping reply: {e}")))?;
            let per = usize::from(reply.keysyms_per_keycode.max(1));
            let mut map = std::collections::HashMap::new();
            for (index, chunk) in reply.keysyms.chunks(per).enumerate() {
                let keycode = first + u8::try_from(index).unwrap_or(u8::MAX);
                for (level, keysym) in chunk.iter().take(2).enumerate() {
                    if *keysym != 0 && !map.contains_key(keysym) {
                        map.insert(*keysym, (keycode, level == 1));
                    }
                }
            }
            Ok(map)
        }

        /// Presses one keysym, optionally holding it down for
        /// `hold_ms` before releasing. With `hold_ms == 0` this
        /// is the historical tap: press and release queued, one
        /// flush. With a hold, the press is flushed first (so
        /// the hold measures key-down time at the server, not
        /// queue time) — and from that flushed press to the
        /// release there is no early return: the release is
        /// attempted unconditionally, so a key this call pressed
        /// is released by this call. A hold therefore cannot
        /// outlive the call that started it, whatever fails
        /// afterwards; MAX_KEY_HOLD_MS bounds even a broker
        /// killed mid-hold.
        fn press_keysym(
            &self,
            keymap: &std::collections::HashMap<u32, (u8, bool)>,
            keysym: u32,
            hold_ms: u64,
        ) -> GuiResult<bool> {
            let Some(&(keycode, shifted)) = keymap.get(&keysym) else {
                return Ok(false);
            };
            let shift_code = if shifted {
                keymap.get(&KEYSYM_SHIFT_L).map(|(code, _)| *code)
            } else {
                None
            };
            if let Some(shift) = shift_code {
                self.fake_key(true, shift)?;
            }
            self.fake_key(true, keycode)?;
            if hold_ms == 0 {
                self.fake_key(false, keycode)?;
                if let Some(shift) = shift_code {
                    self.fake_key(false, shift)?;
                }
                self.conn
                    .flush()
                    .map_err(|e| GuiError::failed(format!("flush after key: {e}")))?;
                return Ok(true);
            }
            self.conn
                .flush()
                .map_err(|e| GuiError::failed(format!("flush after key press: {e}")))?;
            std::thread::sleep(Duration::from_millis(hold_ms));
            let release = self.fake_key(false, keycode);
            let release_shift = shift_code.map(|shift| self.fake_key(false, shift));
            let flush = self.conn.flush();
            release?;
            if let Some(release_shift) = release_shift {
                release_shift?;
            }
            flush.map_err(|e| GuiError::failed(format!("flush after key: {e}")))?;
            Ok(true)
        }

        /// Executes a `key` action — a single entry or a
        /// chord — as one planned timeline on this connection.
        /// Every entry is resolved before the first press (see
        /// `resolve_spec_codes`); the timeline is a pure value
        /// (see `plan_timeline`); and from the first press
        /// there is no exit that skips the release-all: the
        /// guard attempts every outstanding release on success,
        /// on error, and (via Drop) on panic unwind. A chord
        /// therefore cannot strand a key, exactly as the 0.4.0
        /// single hold could not; MAX_CHORD_DELAY_MS +
        /// MAX_KEY_HOLD_MS bounds even a broker killed
        /// mid-chord.
        fn send_key_chord(
            &self,
            keymap: &std::collections::HashMap<u32, (u8, bool)>,
            entries: &[KeyEntry],
        ) -> GuiResult<()> {
            let mut resolved: Vec<ResolvedEntry> = Vec::with_capacity(entries.len());
            for entry in entries {
                resolved.push(ResolvedEntry {
                    codes: resolve_spec_codes(keymap, &entry.spec)?,
                    hold_ms: entry.hold_ms,
                    delay_ms: entry.delay_ms,
                });
            }
            // The authoritative duplicate check, on this
            // server's real keycodes: the same keycode in two
            // entries — directly, or through a shifted alias
            // ("a" in one entry, "A" in another) — would
            // corrupt press/release bookkeeping, so the chord
            // is refused before any press. (The parse-time
            // keysym check catches the common shapes earlier;
            // duplicates within one entry keep the historical
            // tolerance.)
            let mut seen: std::collections::HashMap<u8, usize> = std::collections::HashMap::new();
            for (index, entry) in resolved.iter().enumerate() {
                for code in &entry.codes {
                    match seen.get(code) {
                        Some(&other) if other != index => {
                            return Err(GuiError::bad_arguments(format!(
                                "key chord entries {other} and {index} resolve to the same \
                                 keycode {code}: duplicate keys in one chord are refused"
                            )));
                        }
                        Some(_) => {}
                        None => {
                            seen.insert(*code, index);
                        }
                    }
                }
            }
            let timeline = plan_timeline(&resolved);
            let mut guard = PressedKeys::new(self);
            let outcome = self.execute_timeline(&timeline, &mut guard);
            let release = guard.release_all();
            outcome.and(release)
        }

        /// Walks the timeline: sleep to each distinct offset,
        /// issue that offset's events, flush once — so every
        /// press at one instant is queued before the flush and
        /// a delay-0 chord lands inside a single frame interval
        /// at the server. Any failure aborts the walk; the
        /// caller's release-all covers whatever is down.
        fn execute_timeline(
            &self,
            timeline: &[TimelineEvent],
            guard: &mut PressedKeys<'_>,
        ) -> GuiResult<()> {
            let mut elapsed: u64 = 0;
            let mut index = 0;
            while index < timeline.len() {
                let at = timeline[index].at_ms;
                if at > elapsed {
                    std::thread::sleep(Duration::from_millis(at - elapsed));
                    elapsed = at;
                }
                while index < timeline.len() && timeline[index].at_ms == at {
                    let event = timeline[index];
                    if event.press {
                        guard.press(event.keycode)?;
                    } else {
                        guard.release(event.keycode)?;
                    }
                    index += 1;
                }
                self.conn
                    .flush()
                    .map_err(|e| GuiError::failed(format!("flush during key chord: {e}")))?;
            }
            Ok(())
        }

        fn check_points(&self, window: &WindowInfo, action: &ActuateAction) -> GuiResult<()> {
            for (x, y) in action.points() {
                if x < 0 || y < 0 || x >= window.width as i32 || y >= window.height as i32 {
                    return Err(GuiError::bad_arguments(format!(
                        "point {x},{y} is outside {}'s window ({}x{}): actuation is \
                         confined to the registered window",
                        window.title, window.width, window.height
                    )));
                }
            }
            Ok(())
        }

        fn perform(&self, window: &WindowInfo, action: &ActuateAction) -> GuiResult<Value> {
            let root_point = |x: i32, y: i32| (window.x + x, window.y + y);
            match action {
                ActuateAction::Focus => Ok(json!({"focused_window": window.id})),
                ActuateAction::Click { x, y, button } => {
                    let (rx, ry) = root_point(*x, *y);
                    self.warp(rx, ry)?;
                    self.fake_button(true, *button, rx, ry)?;
                    self.fake_button(false, *button, rx, ry)?;
                    self.conn
                        .flush()
                        .map_err(|e| GuiError::failed(format!("flush after click: {e}")))?;
                    Ok(json!({"clicked": [x, y], "button": button}))
                }
                ActuateAction::DoubleClick { x, y } => {
                    let (rx, ry) = root_point(*x, *y);
                    self.warp(rx, ry)?;
                    for _ in 0..2 {
                        self.fake_button(true, 1, rx, ry)?;
                        self.fake_button(false, 1, rx, ry)?;
                    }
                    self.conn
                        .flush()
                        .map_err(|e| GuiError::failed(format!("flush after double_click: {e}")))?;
                    Ok(json!({"double_clicked": [x, y]}))
                }
                ActuateAction::Key { entries } => {
                    let keymap = self.keymap()?;
                    self.send_key_chord(&keymap, entries)?;
                    if entries.len() == 1 {
                        let entry = &entries[0];
                        Ok(json!({"key": entry.spec, "hold_ms": entry.hold_ms}))
                    } else {
                        Ok(json!({
                            "keys": entries
                                .iter()
                                .map(|entry| {
                                    json!({
                                        "keys": entry.spec,
                                        "hold_ms": entry.hold_ms,
                                        "delay_ms": entry.delay_ms,
                                    })
                                })
                                .collect::<Vec<_>>(),
                        }))
                    }
                }
                ActuateAction::Type { text } => {
                    let keymap = self.keymap()?;
                    let mut typed = 0usize;
                    let mut skipped = 0usize;
                    for ch in text.chars() {
                        let keysym = match ch {
                            '\n' => 0xff0d,
                            '\t' => 0xff09,
                            c if c.is_ascii_graphic() || c == ' ' => c as u32,
                            _ => {
                                skipped += 1;
                                continue;
                            }
                        };
                        if self.press_keysym(&keymap, keysym, 0)? {
                            typed += 1;
                        } else {
                            skipped += 1;
                        }
                    }
                    Ok(json!({"typed_chars": typed, "skipped_chars": skipped}))
                }
                ActuateAction::Scroll { x, y, dx, dy } => {
                    let (rx, ry) = root_point(*x, *y);
                    self.warp(rx, ry)?;
                    let mut steps = 0i32;
                    let mut roll = |button: u8, count: i32| -> GuiResult<()> {
                        for _ in 0..count {
                            self.fake_button(true, button, rx, ry)?;
                            self.fake_button(false, button, rx, ry)?;
                            steps += 1;
                        }
                        Ok(())
                    };
                    // X11 convention: 4/5 = vertical down/up,
                    // 6/7 = horizontal right/left. Steps bounded by
                    // the coordinate bound on dx/dy; clamp hard.
                    let dy = (*dy).clamp(-100, 100);
                    let dx = (*dx).clamp(-100, 100);
                    if dy > 0 {
                        roll(5, dy)?;
                    } else if dy < 0 {
                        roll(4, -dy)?;
                    }
                    if dx > 0 {
                        roll(7, dx)?;
                    } else if dx < 0 {
                        roll(6, -dx)?;
                    }
                    self.conn
                        .flush()
                        .map_err(|e| GuiError::failed(format!("flush after scroll: {e}")))?;
                    Ok(json!({"scrolled": [x, y], "steps": steps}))
                }
                ActuateAction::Drag {
                    from_x,
                    from_y,
                    to_x,
                    to_y,
                } => {
                    let (fx, fy) = root_point(*from_x, *from_y);
                    let (tx, ty) = root_point(*to_x, *to_y);
                    self.warp(fx, fy)?;
                    self.fake_button(true, 1, fx, fy)?;
                    // A few interpolated steps so applications
                    // that track motion see a drag, not a teleport.
                    for step in 1..=4 {
                        let mx = fx + (tx - fx) * step / 4;
                        let my = fy + (ty - fy) * step / 4;
                        self.warp(mx, my)?;
                    }
                    self.fake_button(false, 1, tx, ty)?;
                    self.conn
                        .flush()
                        .map_err(|e| GuiError::failed(format!("flush after drag: {e}")))?;
                    Ok(json!({"dragged": [[from_x, from_y], [to_x, to_y]]}))
                }
            }
        }
    }

    impl GuiBackend for X11Backend {
        fn observe(&self, app: &GuiApp, kind: ObserveKind) -> GuiResult<ObserveOutcome> {
            let session = self.connect()?;
            match kind {
                ObserveKind::Windows => {
                    let (windows, _) = session.resolve(app)?;
                    Ok(ObserveOutcome {
                        frame: None,
                        target: None,
                        payload: json!({
                            "app": app.name,
                            "windows": windows,
                        }),
                    })
                }
                ObserveKind::State => {
                    let all = session.windows()?;
                    let focused = all.iter().find(|w| w.focused);
                    let focused_id = focused.map(|w| w.id);
                    let focused_is_app = focused.map(|w| window_matches(app, w)).unwrap_or(false);
                    Ok(ObserveOutcome {
                        frame: None,
                        target: None,
                        payload: json!({
                            "app": app.name,
                            "focused_window": focused_id,
                            "focused_title": focused.map(|w| w.title.clone()),
                            "focused_is_app": focused_is_app,
                            "app_windows": all.iter().filter(|w| window_matches(app, w)).count(),
                        }),
                    })
                }
                ObserveKind::Screenshot => {
                    let (_, target) = session.resolve(app)?;
                    let frame = session.screenshot(&target)?;
                    let payload = json!({
                        "app": app.name,
                        "window": target.id,
                        "title": target.title,
                        "x": target.x,
                        "y": target.y,
                        "width": frame.width,
                        "height": frame.height,
                        "sha256": frame.digest(),
                    });
                    Ok(ObserveOutcome {
                        target: Some(format!("window {} {:?}", target.id, target.title)),
                        payload,
                        frame: Some(frame),
                    })
                }
            }
        }

        /// Display geometry from the X core protocol (root
        /// dimensions + physical size) plus a RandR probe for the
        /// virtual-display flag: Xvfb exposes exactly one output,
        /// named "screen"; a live display names its connectors
        /// (eDP-1, HDMI-A-1, ...). A failed RandR probe reports
        /// `virtual_display = false` — the conservative reading.
        fn display_geometry(&self) -> GuiResult<DisplayGeometry> {
            use x11rb::protocol::randr::ConnectionExt as _;
            let session = self.connect()?;
            let setup = session.conn.setup();
            let Some(screen) = setup.roots.iter().find(|s| s.root == session.root) else {
                return Err(GuiError::failed("the root window is not in the X setup"));
            };
            let root_width = u32::from(screen.width_in_pixels);
            let root_height = u32::from(screen.height_in_pixels);
            let width_mm = u32::from(screen.width_in_millimeters);
            let height_mm = u32::from(screen.height_in_millimeters);
            let scale_factor = if width_mm > 0 {
                let dpi = f64::from(root_width) * 25.4 / f64::from(width_mm);
                (dpi / 96.0 * 1000.0).round() / 1000.0
            } else {
                1.0
            };
            let virtual_display = (|| -> Option<bool> {
                let resources = session
                    .conn
                    .randr_get_screen_resources_current(session.root)
                    .ok()?
                    .reply()
                    .ok()?;
                if resources.outputs.is_empty() {
                    return None;
                }
                let mut all_virtual = true;
                for output in &resources.outputs {
                    let info = session
                        .conn
                        .randr_get_output_info(*output, resources.config_timestamp)
                        .ok()?
                        .reply()
                        .ok()?;
                    if info.name != b"screen" {
                        all_virtual = false;
                    }
                }
                Some(all_virtual)
            })()
            .unwrap_or(false);
            Ok(DisplayGeometry {
                display: self.display_name(),
                root_width,
                root_height,
                width_mm: (width_mm > 0).then_some(width_mm),
                height_mm: (height_mm > 0).then_some(height_mm),
                scale_factor,
                virtual_display,
            })
        }

        fn actuate(&self, app: &GuiApp, action: &ActuateAction) -> GuiResult<ActuateOutcome> {
            let session = self.connect()?;
            let (_, target) = session.resolve(app)?;
            session.check_points(&target, action)?;
            // Bracket first: an actuation that cannot be bracketed
            // does not happen — the op log is the non-idempotency
            // record and it must hold both sides of the action.
            let pre = session.screenshot(&target)?;
            // Pool/swallow cure: keyboard-bearing actions are
            // bracketed by focus verification — confirmed before
            // the first key is sent, re-read immediately after
            // the last one. Pointer actions are delivered by
            // coordinates, not focus, so they keep the plain
            // best-effort focus request.
            let keyboard_bearing = matches!(
                action,
                ActuateAction::Key { .. } | ActuateAction::Type { .. } | ActuateAction::Focus
            );
            if keyboard_bearing {
                session.focus_window_verified(&target)?;
            } else {
                session.focus_window(&target)?;
            }
            let detail = session.perform(&target, action)?;
            if keyboard_bearing && !session.focus_on_target(&target)? {
                return Err(GuiError::new(
                    codes::FOCUS_UNCONFIRMED,
                    format!(
                        "input focus left {}'s window {} during the actuation: \
                         the keys were sent while delivery could not be assured \
                         and may have landed in another window, so the actuation \
                         is reported failed rather than ok",
                        target.title, target.id
                    ),
                ));
            }
            std::thread::sleep(Duration::from_millis(ACTUATION_SETTLE_MS));
            // Pool/swallow cure: a failed closing bracket is a
            // failed actuation. The pre-0.7.0 code swallowed the
            // error (`.ok()`) and reported ok with a
            // `post_screenshot_failed` flag — an actuation whose
            // closing evidence could not be captured is not ok.
            let post = Some(session.screenshot(&target).map_err(|e| {
                GuiError::failed(format!(
                    "post-action screenshot failed: {} \
                     (the action was performed, but its closing bracket could not be captured)",
                    e.message
                ))
            })?);
            Ok(ActuateOutcome {
                pre,
                post,
                target: format!(
                    "{} window {} {:?}",
                    action.describe(),
                    target.id,
                    truncate_title(&target.title)
                ),
                detail,
            })
        }

        fn sequence(
            &self,
            app: &GuiApp,
            plan: &crate::sequence::SequenceSpec,
        ) -> GuiResult<SequenceOutcome> {
            use crate::sequence::{ResolvedSeqEvent, group_schedule, run_schedule};
            let session = self.connect()?;
            let (_, target) = session.resolve(app)?;
            // Bracket first, exactly as actuate: a sequence
            // that cannot be bracketed does not happen.
            let pre = session.screenshot(&target)?;
            // Verified focus, the pool/swallow cure's discipline
            // (0.7.0): XTest delivers to whatever holds focus at
            // that instant, so an unverified focus could pour a
            // whole timeline into the wrong window.
            session.focus_window_verified(&target)?;
            let keymap = session.keymap()?;
            // Resolve every event before the first press (the
            // chord discipline): a bad entry refuses the call
            // with zero input delivered. The state machine is
            // re-run on keycodes — authoritative for layout
            // aliases the keysym-level check cannot see.
            let mut resolved: Vec<(u64, ResolvedSeqEvent)> =
                Vec::with_capacity(plan.events.len() * 2);
            let mut down: Vec<(Vec<u8>, String)> = Vec::new();
            for event in &plan.events {
                let codes = resolve_seq_spec_codes(&keymap, &event.spec)?;
                let mut set = codes.clone();
                set.sort_unstable();
                set.dedup();
                if event.press {
                    if let Some((_, other)) = down
                        .iter()
                        .find(|(held, _)| held.iter().any(|code| set.contains(code)))
                    {
                        return Err(GuiError::bad_arguments(format!(
                            "sequence presses {:?} at {} ms while {:?} is still down \
                             (a keycode is shared): duplicate keys are refused",
                            event.spec, event.at_ms, other
                        )));
                    }
                    down.push((set, event.spec.clone()));
                    for &keycode in &codes {
                        resolved.push((
                            event.at_ms,
                            ResolvedSeqEvent {
                                keycode,
                                press: true,
                            },
                        ));
                    }
                } else {
                    match down.iter().position(|(held, _)| *held == set) {
                        Some(position) => {
                            down.remove(position);
                        }
                        None => {
                            return Err(GuiError::bad_arguments(format!(
                                "sequence releases {:?} at {} ms, but that key set is not down",
                                event.spec, event.at_ms
                            )));
                        }
                    }
                    for &keycode in codes.iter().rev() {
                        resolved.push((
                            event.at_ms,
                            ResolvedSeqEvent {
                                keycode,
                                press: false,
                            },
                        ));
                    }
                }
            }
            let key_events = resolved.len();
            let groups = group_schedule(&resolved, &plan.checkpoints);
            let mut guard = PressedKeys::new(&session);
            let run = {
                let mut sink = X11SeqSink {
                    guard: &mut guard,
                    target: &target,
                };
                run_schedule(&groups, &plan.checkpoints, &mut sink)
            };
            // The release-all runs on every path out of the
            // run — completion, abort, trailing downs — and a
            // failure after a completed run fails the call,
            // exactly as a chord's release failure does: a key
            // may be stuck, and that is not a success.
            let release = guard.release_all();
            if run.completed {
                release?;
            }
            std::thread::sleep(Duration::from_millis(ACTUATION_SETTLE_MS));
            let post = session.screenshot(&target).ok();
            let mut checkpoint_outcomes: Vec<CheckpointOutcome> =
                Vec::with_capacity(run.checkpoints.len());
            let mut checkpoint_json: Vec<Value> = Vec::with_capacity(run.checkpoints.len());
            for result in run.checkpoints {
                let crate::sequence::CheckpointResult {
                    index,
                    at_ms,
                    captured_at_ms,
                    shot,
                    error,
                } = result;
                let spec = &plan.checkpoints[index];
                checkpoint_json.push(json!({
                    "label": spec.label,
                    "at_ms": at_ms,
                    "captured_at_ms": captured_at_ms,
                    "sha256": shot.as_ref().map(|frame| frame.digest()),
                    "capture_failed": error.is_some(),
                    "error": error.clone(),
                }));
                checkpoint_outcomes.push(CheckpointOutcome {
                    label: spec.label.clone(),
                    at_ms,
                    captured_at_ms,
                    frame: shot,
                    error,
                });
            }
            let detail = json!({
                "sequence": {
                    "spec_events": plan.events.len(),
                    "key_events": key_events,
                    "events_issued": run.events_issued,
                    "checkpoints": plan.checkpoints.len(),
                    "duration_ms": plan.duration_ms,
                    "wall_ms": run.wall_ms,
                    "timing": run.timing.to_json(),
                    "released_at_end": plan.released_at_end,
                    "completed": run.completed,
                    "abort": run.abort,
                },
                "checkpoints": checkpoint_json,
            });
            Ok(SequenceOutcome {
                pre,
                post,
                target: format!(
                    "sequence {} events {} checkpoints window {} {:?}",
                    plan.events.len(),
                    plan.checkpoints.len(),
                    target.id,
                    truncate_title(&target.title)
                ),
                detail,
                checkpoints: checkpoint_outcomes,
            })
        }
    }

    fn truncate_title(title: &str) -> String {
        const MAX_TITLE_CHARS: usize = 80;
        if title.chars().count() <= MAX_TITLE_CHARS {
            title.to_string()
        } else {
            format!(
                "{}…",
                title.chars().take(MAX_TITLE_CHARS).collect::<String>()
            )
        }
    }

    /// Converts a ZPixmap GetImage reply (depth 24 or 32, BGRA
    /// byte order on little-endian servers) into an RGB8 PNG.
    fn frame_from_zpixmap(
        reply: &x11rb::protocol::xproto::GetImageReply,
        width: u32,
        height: u32,
    ) -> GuiResult<Frame> {
        if reply.depth != 24 && reply.depth != 32 {
            return Err(GuiError::failed(format!(
                "unsupported root window depth {} (need 24 or 32)",
                reply.depth
            )));
        }
        let (w, h) = (width as usize, height as usize);
        let expected = w
            .checked_mul(h)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| GuiError::failed("frame size overflow".to_string()))?;
        if reply.data.len() < expected {
            return Err(GuiError::failed(format!(
                "get_image returned {} bytes, expected at least {expected}",
                reply.data.len()
            )));
        }
        let mut rgb = Vec::with_capacity(w * h * 3);
        for pixel in reply.data[..expected].as_chunks::<4>().0 {
            // ZPixmap depth-24/32 pixels are B, G, R, (pad) in
            // memory order on the (little-endian) servers Seahawk
            // runs against.
            rgb.push(pixel[2]);
            rgb.push(pixel[1]);
            rgb.push(pixel[0]);
        }
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, width, height);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder
                .write_header()
                .map_err(|e| GuiError::failed(format!("png header: {e}")))?;
            writer
                .write_image_data(&rgb)
                .map_err(|e| GuiError::failed(format!("png data: {e}")))?;
        }
        Ok(Frame { png, width, height })
    }

    // Keep protocol event types referenced: fake_input is the
    // XTest path, but the event structs document the shapes the
    // server synthesizes; silence unused-import drift across
    // x11rb feature sets.
    #[allow(dead_code)]
    type _EventDoc = (
        Event,
        ButtonPressEvent,
        ButtonReleaseEvent,
        KeyPressEvent,
        KeyReleaseEvent,
        MotionNotifyEvent,
        GetGeometryReply,
        PropMode,
    );
}

use x11::X11Backend;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn focus_confirmed_decision() {
        // The target itself holds focus.
        assert!(focus_confirmed(42, 42, &[]));
        // A descendant of the target holds focus (the target is
        // in the focused window's parent chain).
        assert!(focus_confirmed(43, 42, &[44, 42, 1_000]));
        // An unrelated window holds focus.
        assert!(!focus_confirmed(43, 42, &[44, 45]));
        assert!(!focus_confirmed(43, 42, &[]));
        // None (0) and PointerRoot (1) never confirm, even with
        // the target in the chain: delivery is unassured in both
        // states.
        assert!(!focus_confirmed(0, 42, &[42]));
        assert!(!focus_confirmed(1, 42, &[42]));
    }

    #[test]
    fn observe_vocabulary_is_closed() {
        assert_eq!(parse_observe(&json!({})).unwrap(), ObserveKind::Screenshot);
        assert_eq!(
            parse_observe(&json!({"action": "windows"})).unwrap(),
            ObserveKind::Windows
        );
        match parse_observe(&json!({"action": "run_command"})) {
            Err(e) => assert_eq!(e.code, codes::GUI_UNKNOWN_ACTION),
            Ok(kind) => panic!("unknown observe action accepted: {kind:?}"),
        }
    }

    #[test]
    fn actuate_vocabulary_refuses_execute_shaped_actions() {
        // The S4.3 seam: an execute attempt through an actuate
        // registration dies in the parser, before any backend.
        for action in ["run_command", "execute", "shell", "type_text", "screenshot"] {
            match parse_actuate(&json!({"action": action, "text": "id", "x": 1, "y": 1})) {
                Err(e) => assert_eq!(e.code, codes::GUI_UNKNOWN_ACTION, "{action}"),
                Ok(parsed) => panic!("action {action} accepted as {parsed:?}"),
            }
        }
    }

    #[test]
    fn actuate_arguments_are_validated_and_bounded() {
        match parse_actuate(&json!({"action": "click", "x": -5, "y": 10})) {
            Err(e) => assert_eq!(e.code, codes::BAD_ARGUMENTS),
            Ok(a) => panic!("negative coordinate accepted: {a:?}"),
        }
        match parse_actuate(&json!({"action": "click", "x": 10})) {
            Err(e) => assert_eq!(e.code, codes::BAD_ARGUMENTS),
            Ok(a) => panic!("missing y accepted: {a:?}"),
        }
        let long = "x".repeat(MAX_TYPE_TEXT_CHARS + 1);
        match parse_actuate(&json!({"action": "type", "text": long})) {
            Err(e) => assert_eq!(e.code, codes::BAD_ARGUMENTS),
            Ok(a) => panic!("over-long type text accepted: {a:?}"),
        }
        let ok = parse_actuate(&json!({"action": "key", "keys": "ctrl+s"})).unwrap();
        assert_eq!(
            ok,
            ActuateAction::Key {
                entries: vec![KeyEntry {
                    spec: "ctrl+s".to_string(),
                    hold_ms: 0,
                    delay_ms: 0,
                }]
            }
        );
        let click = parse_actuate(&json!({"action": "click", "x": 3, "y": 4})).unwrap();
        assert_eq!(
            click,
            ActuateAction::Click {
                x: 3,
                y: 4,
                button: 1
            }
        );
    }

    #[test]
    fn key_hold_is_optional_bounded_and_never_clamped() {
        // A hold inside the cap parses verbatim and shows in
        // the op-log description.
        let held =
            parse_actuate(&json!({"action": "key", "keys": "Right", "hold_ms": 250})).unwrap();
        assert_eq!(
            held,
            ActuateAction::Key {
                entries: vec![KeyEntry {
                    spec: "Right".to_string(),
                    hold_ms: 250,
                    delay_ms: 0,
                }]
            }
        );
        assert_eq!(held.describe(), "key Right hold 250ms");
        // The cap itself is accepted.
        let at_cap =
            parse_actuate(&json!({"action": "key", "keys": "a", "hold_ms": MAX_KEY_HOLD_MS}))
                .unwrap();
        assert_eq!(
            at_cap,
            ActuateAction::Key {
                entries: vec![KeyEntry {
                    spec: "a".to_string(),
                    hold_ms: MAX_KEY_HOLD_MS,
                    delay_ms: 0,
                }]
            }
        );
        // Over-cap, negative, fractional, and string holds are
        // refused as argument failures — never clamped into a
        // shorter hold than the caller asked for.
        for bad in [
            json!({"action": "key", "keys": "a", "hold_ms": MAX_KEY_HOLD_MS + 1}),
            json!({"action": "key", "keys": "a", "hold_ms": -1}),
            json!({"action": "key", "keys": "a", "hold_ms": 250.5}),
            json!({"action": "key", "keys": "a", "hold_ms": "250"}),
        ] {
            match parse_actuate(&bad) {
                Err(e) => assert_eq!(e.code, codes::BAD_ARGUMENTS, "{bad}"),
                Ok(a) => panic!("invalid hold accepted: {a:?}"),
            }
        }
        // hold_ms is a key-action argument only: other actions
        // ignore it exactly as they ignore any foreign field.
        let click =
            parse_actuate(&json!({"action": "click", "x": 1, "y": 2, "hold_ms": 250})).unwrap();
        assert_eq!(
            click,
            ActuateAction::Click {
                x: 1,
                y: 2,
                button: 1
            }
        );
    }

    #[test]
    fn window_matching_uses_class_instance_and_title() {
        let app = GuiApp {
            name: "comfyui".to_string(),
            display_name: "ComfyUI".to_string(),
            window_match: vec!["ComfyUI".to_string()],
        };
        let browser = WindowInfo {
            id: 7,
            wm_class: "Chromium".to_string(),
            instance: "chromium".to_string(),
            title: "*Unsaved Workflow - ComfyUI".to_string(),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            focused: true,
            matched: false,
        };
        assert!(window_matches(&app, &browser), "title substring must match");
        let other = WindowInfo {
            title: "Terminal".to_string(),
            ..browser.clone()
        };
        assert!(!window_matches(&app, &other));
        let blender_app = GuiApp {
            name: "blender".to_string(),
            display_name: "Blender".to_string(),
            window_match: vec!["Blender".to_string()],
        };
        let blender = WindowInfo {
            wm_class: "Blender".to_string(),
            title: String::new(),
            ..browser
        };
        assert!(
            window_matches(&blender_app, &blender),
            "class equality must match"
        );
    }

    #[test]
    fn key_spec_grammar_parses_modifiers_then_main() {
        let parsed = parse_key_spec("ctrl+shift+s").unwrap();
        assert_eq!(
            parsed.modifiers,
            vec![
                ("ctrl".to_string(), KEYSYM_CONTROL_L),
                ("shift".to_string(), KEYSYM_SHIFT_L),
            ]
        );
        assert_eq!(parsed.main, ("s".to_string(), u32::from(b's')));
        // Aliases resolve to the same keysyms.
        let aliased = parse_key_spec("control+alt+F4").unwrap();
        assert_eq!(aliased.modifiers[0].1, KEYSYM_CONTROL_L);
        assert_eq!(aliased.modifiers[1].1, KEYSYM_ALT_L);
        assert_eq!(aliased.main.1, 0xffc1);
    }

    #[test]
    fn key_chord_array_of_strings_shares_the_top_level_hold() {
        let chord = parse_actuate(&json!({
            "action": "key",
            "keys": ["Down", "w"],
            "hold_ms": 2000,
        }))
        .unwrap();
        assert_eq!(
            chord,
            ActuateAction::Key {
                entries: vec![
                    KeyEntry {
                        spec: "Down".to_string(),
                        hold_ms: 2000,
                        delay_ms: 0,
                    },
                    KeyEntry {
                        spec: "w".to_string(),
                        hold_ms: 2000,
                        delay_ms: 0,
                    },
                ]
            }
        );
        assert_eq!(chord.describe(), "keys [Down hold 2000ms + w hold 2000ms]");
    }

    #[test]
    fn key_chord_object_entries_carry_their_own_hold_and_delay() {
        let chord = parse_actuate(&json!({
            "action": "key",
            "keys": [
                {"keys": "Right", "hold_ms": 1200},
                {"keys": "a", "delay_ms": 300, "hold_ms": 300},
            ],
        }))
        .unwrap();
        assert_eq!(
            chord,
            ActuateAction::Key {
                entries: vec![
                    KeyEntry {
                        spec: "Right".to_string(),
                        hold_ms: 1200,
                        delay_ms: 0,
                    },
                    KeyEntry {
                        spec: "a".to_string(),
                        hold_ms: 300,
                        delay_ms: 300,
                    },
                ]
            }
        );
        assert_eq!(
            chord.describe(),
            "keys [Right hold 1200ms, a @300 hold 300ms]"
        );
        // An object entry without hold_ms inherits the
        // top-level default; without delay_ms it starts at 0.
        let inherited = parse_actuate(&json!({
            "action": "key",
            "keys": [{"keys": "Down"}],
            "hold_ms": 750,
        }))
        .unwrap();
        assert_eq!(
            inherited,
            ActuateAction::Key {
                entries: vec![KeyEntry {
                    spec: "Down".to_string(),
                    hold_ms: 750,
                    delay_ms: 0,
                }]
            }
        );
    }

    #[test]
    fn key_chord_single_entry_array_keeps_the_legacy_description() {
        let held = parse_actuate(&json!({
            "action": "key",
            "keys": [{"keys": "Right", "hold_ms": 250}],
        }))
        .unwrap();
        assert_eq!(held.describe(), "key Right hold 250ms");
        let tapped = parse_actuate(&json!({"action": "key", "keys": ["Return"]})).unwrap();
        assert_eq!(tapped.describe(), "key Return");
    }

    #[test]
    fn key_chord_refuses_bad_shapes() {
        for bad in [
            json!({"action": "key", "keys": []}),
            json!({"action": "key", "keys": ["a", "b", "c", "d", "e"]}),
            json!({"action": "key", "keys": 42}),
            json!({"action": "key", "keys": [42]}),
            json!({"action": "key", "keys": [{"hold_ms": 100}]}),
            json!({"action": "key", "keys": [{"keys": "a", "hold_ms": "100"}]}),
            json!({"action": "key", "keys": [""]}),
        ] {
            match parse_actuate(&bad) {
                Err(e) => assert_eq!(e.code, codes::BAD_ARGUMENTS, "{bad}"),
                Ok(a) => panic!("bad chord accepted: {bad} -> {a:?}"),
            }
        }
    }

    #[test]
    fn key_chord_refuses_out_of_bounds_entry_numbers() {
        // Per-entry holds and delays are never clamped: the
        // caller asked for a timing this surface will not
        // perform.
        for bad in [
            json!({"action": "key", "keys": [{"keys": "a", "hold_ms": MAX_KEY_HOLD_MS + 1}]}),
            json!({"action": "key", "keys": [{"keys": "a", "delay_ms": MAX_CHORD_DELAY_MS + 1}]}),
            json!({"action": "key", "keys": [{"keys": "a", "hold_ms": -1}]}),
            json!({"action": "key", "keys": [{"keys": "a", "delay_ms": -1}]}),
            json!({"action": "key", "keys": [{"keys": "a", "delay_ms": 0.5}]}),
        ] {
            match parse_actuate(&bad) {
                Err(e) => assert_eq!(e.code, codes::BAD_ARGUMENTS, "{bad}"),
                Ok(a) => panic!("out-of-bounds chord accepted: {bad} -> {a:?}"),
            }
        }
        // The caps themselves are accepted.
        let at_caps = parse_actuate(&json!({
            "action": "key",
            "keys": [{"keys": "a", "hold_ms": MAX_KEY_HOLD_MS, "delay_ms": MAX_CHORD_DELAY_MS}],
        }))
        .unwrap();
        assert_eq!(
            at_caps,
            ActuateAction::Key {
                entries: vec![KeyEntry {
                    spec: "a".to_string(),
                    hold_ms: MAX_KEY_HOLD_MS,
                    delay_ms: MAX_CHORD_DELAY_MS,
                }]
            }
        );
    }

    #[test]
    fn key_chord_refuses_duplicate_keys_across_entries() {
        for bad in [
            json!({"action": "key", "keys": ["a", "a"]}),
            json!({"action": "key", "keys": ["ctrl+a", "a"]}),
            json!({"action": "key", "keys": ["A", "shift+a"]}),
            json!({"action": "key", "keys": ["Down", "ctrl+Down"]}),
        ] {
            match parse_actuate(&bad) {
                Err(e) => assert_eq!(e.code, codes::BAD_ARGUMENTS, "{bad}"),
                Ok(a) => panic!("duplicate chord accepted: {bad} -> {a:?}"),
            }
        }
        // The same key twice inside ONE entry keeps the
        // historical tolerance (it presses and releases as
        // listed, exactly as the pre-chord surface did).
        assert!(parse_actuate(&json!({"action": "key", "keys": "ctrl+control+s"})).is_ok());
    }

    #[test]
    fn key_chord_refuses_unknown_names_at_parse_time() {
        // The grill's reproduction case: a second independent
        // key spelled into modifier position.
        match parse_actuate(&json!({"action": "key", "keys": "Down+w"})) {
            Err(e) => {
                assert_eq!(e.code, codes::BAD_ARGUMENTS);
                assert!(
                    e.message.contains("unknown modifier \"down\""),
                    "{}",
                    e.message
                );
            }
            Ok(a) => panic!("inexpressible chord accepted: {a:?}"),
        }
        match parse_actuate(&json!({"action": "key", "keys": ["ctrl+nosuchkey"]})) {
            Err(e) => assert_eq!(e.code, codes::BAD_ARGUMENTS),
            Ok(a) => panic!("unknown key accepted: {a:?}"),
        }
    }

    #[test]
    fn chord_timeline_single_entry_is_the_degenerate_case() {
        let timeline = plan_timeline(&[ResolvedEntry {
            codes: vec![116],
            hold_ms: 2000,
            delay_ms: 0,
        }]);
        assert_eq!(
            timeline,
            vec![
                TimelineEvent {
                    at_ms: 0,
                    keycode: 116,
                    press: true,
                },
                TimelineEvent {
                    at_ms: 2000,
                    keycode: 116,
                    press: false,
                },
            ]
        );
    }

    #[test]
    fn chord_timeline_two_entries_overlap_fully() {
        let timeline = plan_timeline(&[
            ResolvedEntry {
                codes: vec![116],
                hold_ms: 2000,
                delay_ms: 0,
            },
            ResolvedEntry {
                codes: vec![25],
                hold_ms: 2000,
                delay_ms: 0,
            },
        ]);
        assert_eq!(
            timeline,
            vec![
                TimelineEvent {
                    at_ms: 0,
                    keycode: 116,
                    press: true,
                },
                TimelineEvent {
                    at_ms: 0,
                    keycode: 25,
                    press: true,
                },
                TimelineEvent {
                    at_ms: 2000,
                    keycode: 116,
                    press: false,
                },
                TimelineEvent {
                    at_ms: 2000,
                    keycode: 25,
                    press: false,
                },
            ]
        );
    }

    #[test]
    fn chord_timeline_stagger_orders_events_and_reverses_releases() {
        let timeline = plan_timeline(&[
            ResolvedEntry {
                codes: vec![37, 25],
                hold_ms: 500,
                delay_ms: 0,
            },
            ResolvedEntry {
                codes: vec![38],
                hold_ms: 300,
                delay_ms: 300,
            },
        ]);
        assert_eq!(
            timeline,
            vec![
                TimelineEvent {
                    at_ms: 0,
                    keycode: 37,
                    press: true,
                },
                TimelineEvent {
                    at_ms: 0,
                    keycode: 25,
                    press: true,
                },
                TimelineEvent {
                    at_ms: 300,
                    keycode: 38,
                    press: true,
                },
                TimelineEvent {
                    at_ms: 500,
                    keycode: 25,
                    press: false,
                },
                TimelineEvent {
                    at_ms: 500,
                    keycode: 37,
                    press: false,
                },
                TimelineEvent {
                    at_ms: 600,
                    keycode: 38,
                    press: false,
                },
            ]
        );
    }

    #[test]
    fn chord_timeline_tap_press_precedes_its_release() {
        let timeline = plan_timeline(&[ResolvedEntry {
            codes: vec![30],
            hold_ms: 0,
            delay_ms: 0,
        }]);
        assert_eq!(timeline.len(), 2);
        assert!(timeline[0].press && !timeline[1].press);
        assert_eq!(timeline[0].at_ms, timeline[1].at_ms);
    }

    #[test]
    fn chord_timeline_span_is_the_max_not_the_sum() {
        let entries: Vec<ResolvedEntry> = (0..MAX_CHORD_KEYS)
            .map(|_| ResolvedEntry {
                codes: vec![30],
                hold_ms: MAX_KEY_HOLD_MS,
                delay_ms: MAX_CHORD_DELAY_MS,
            })
            .collect();
        let timeline = plan_timeline(&entries);
        let span = timeline.iter().map(|event| event.at_ms).max().unwrap();
        assert_eq!(span, MAX_CHORD_DELAY_MS + MAX_KEY_HOLD_MS);
    }

    struct FakeBackend {
        actuated: Mutex<Vec<ActuateAction>>,
    }

    impl GuiBackend for FakeBackend {
        fn observe(&self, app: &GuiApp, kind: ObserveKind) -> GuiResult<ObserveOutcome> {
            Ok(ObserveOutcome {
                frame: None,
                target: None,
                payload: json!({"app": app.name, "kind": format!("{kind:?}")}),
            })
        }

        fn actuate(&self, app: &GuiApp, action: &ActuateAction) -> GuiResult<ActuateOutcome> {
            self.actuated
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(action.clone());
            let frame = Frame {
                png: vec![1, 2, 3],
                width: 2,
                height: 2,
            };
            Ok(ActuateOutcome {
                target: format!("{} window 1", action.describe()),
                detail: json!({"app": app.name}),
                pre: frame.clone(),
                post: Some(frame),
            })
        }
    }

    #[test]
    fn gui_facade_parses_then_drives_backend() {
        let app = GuiApp {
            name: "blender".to_string(),
            display_name: "Blender".to_string(),
            window_match: vec!["Blender".to_string()],
        };
        let gui = Gui::with_backend(Box::new(FakeBackend {
            actuated: Mutex::new(Vec::new()),
        }));
        let outcome = gui
            .actuate(&app, &json!({"action": "click", "x": 10, "y": 20}))
            .expect("actuate");
        assert_eq!(outcome.pre.digest().len(), 64);
        assert!(outcome.target.contains("click 10,20"));
        // Unknown actions never reach the backend.
        match gui.actuate(&app, &json!({"action": "run_command", "x": 1, "y": 1})) {
            Err(e) => assert_eq!(e.code, codes::GUI_UNKNOWN_ACTION),
            Ok(_) => panic!("unknown action reached the backend"),
        }
    }

    #[test]
    fn x11_backend_without_a_display_fails_closed() {
        let backend = X11Backend {
            display: Some("seahawk-no-such-display:99".to_string()),
        };
        let app = GuiApp {
            name: "blender".to_string(),
            display_name: "Blender".to_string(),
            window_match: vec!["Blender".to_string()],
        };
        match backend.observe(&app, ObserveKind::Windows) {
            Err(e) => assert_eq!(e.code, codes::GUI_UNAVAILABLE),
            Ok(_) => panic!("observe against a dead display must fail closed"),
        }
    }
}
