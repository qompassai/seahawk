//! Seahawk binary: the era guard owns the real stdin/stdout; the
//! rmcp service sits behind a tokio duplex (fleet template). On
//! stdin EOF the guard shuts the duplex write side down explicitly
//! (a split write half's drop alone never closes the shared
//! stream) and `main` cancels the service, bounded by
//! `SHUTDOWN_DEADLINE`; a parent-death watchdog covers the case
//! where stdin never EOFs. Teardown is bounded too: the runtime
//! is shut down with `shutdown_timeout` (see `main`), because a
//! plain runtime drop waits indefinitely for the stdin blocking
//! read — with stdin held open by a third process that wait is
//! the orphan flaw's second half. `waiting()` — never dropping the
//! RunningService — is what keeps the broker alive across requests.
//!
//! Usage: `seahawk [--profile <spec>] [config.toml]` — config
//! path from the positional argument, else `$SEAHAWK_CONFIG`,
//! else `$XDG_CONFIG_HOME/seahawk/seahawk.toml` (with
//! `$XDG_CONFIG_HOME` itself falling back to `~/.config`). The
//! tool-surface profile (D-934)
//! resolves `--profile` → `$SEAHAWK_TOOL_PROFILE` → the config
//! file's `tool_profile` → default `core`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use rmcp::ServiceExt;

use std::time::Duration;

use seahawk::config::Config;
use seahawk::downstream::Downstream;
use seahawk::guard::{GuardAuth, Ordering, guard_incoming, pump_responses};
use seahawk::oplog::OpLog;
use seahawk::server::SeahawkServer;

/// Launch arguments: the config path plus the optional
/// `--profile` tool-surface selector (D-934).
struct LaunchArgs {
    config_path: PathBuf,
    profile: Option<String>,
}

/// Parses the launch line: `seahawk [--profile <spec>] [config.toml]`.
/// The config path falls back to `$SEAHAWK_CONFIG`, then to the
/// XDG config home (see `resolve_config_path`).
/// Unknown or repeated arguments are refused (fail-closed): a
/// mistyped launch line must never silently start a differently
/// scoped broker.
fn parse_launch_args() -> anyhow::Result<LaunchArgs> {
    let mut config_path: Option<PathBuf> = None;
    let mut profile_spec: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--profile" {
            let Some(value) = args.next() else {
                bail!(
                    "--profile requires a value (valid: {})",
                    seahawk::profile::VALID_WORDS
                );
            };
            if profile_spec.replace(value).is_some() {
                bail!("--profile given more than once");
            }
        } else if let Some(value) = arg.strip_prefix("--profile=") {
            if value.is_empty() {
                bail!(
                    "--profile requires a non-empty value (valid: {})",
                    seahawk::profile::VALID_WORDS
                );
            }
            if profile_spec.replace(value.to_string()).is_some() {
                bail!("--profile given more than once");
            }
        } else if arg.starts_with("--") {
            bail!(
                "unknown argument {arg:?} \
                 (usage: seahawk [--profile <spec>] [config.toml])"
            );
        } else if config_path.is_none() {
            config_path = Some(PathBuf::from(arg));
        } else {
            bail!(
                "unexpected extra argument {arg:?} \
                 (usage: seahawk [--profile <spec>] [config.toml])"
            );
        }
    }
    let config_path = match config_path {
        Some(path) => path,
        None => resolve_config_path()?,
    };
    Ok(LaunchArgs {
        config_path,
        profile: profile_spec,
    })
}

/// The XDG config home: `$XDG_CONFIG_HOME` when set and
/// non-empty, else `~/.config` (the XDG default, resolved from
/// `$HOME`, matching the `HOME` pattern used elsewhere in this
/// tree). `None` only when neither source names a directory.
fn xdg_config_home() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("XDG_CONFIG_HOME")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".config"))
}

fn resolve_config_path() -> anyhow::Result<PathBuf> {
    if let Ok(path) = std::env::var("SEAHAWK_CONFIG")
        && !path.is_empty()
    {
        return Ok(PathBuf::from(path));
    }
    if let Some(config_home) = xdg_config_home() {
        let xdg_path = config_home.join("seahawk").join("seahawk.toml");
        if xdg_path.exists() {
            return Ok(xdg_path);
        }
    }
    bail!(
        "no config found: pass a config path as an argument, set SEAHAWK_CONFIG, \
         or place seahawk.toml at $XDG_CONFIG_HOME/seahawk/seahawk.toml \
         (default ~/.config/seahawk/seahawk.toml)"
    )
}

/// How often the parent-death watchdog re-reads the parent PID.
/// Sub-second so an orphaned broker dies promptly; cheap enough
/// (one small `/proc` read) to run for the process's whole life.
const PARENT_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Orderly-shutdown deadline once stdin ends or the parent dies:
/// the service gets this long to finish cleanup before `main`
/// returns and the runtime tears the process down.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(5);
/// Consecutive parent-PID read failures tolerated before the
/// watchdog treats the parent as gone (fail-closed): a `/proc`
/// that cannot be read cannot prove the parent still lives.
const PARENT_READ_FAILURE_LIMIT: u32 = 20;

/// The current parent PID, read from `/proc/self/stat` (field 4;
/// the comm field may contain spaces/parens, so parsing resumes
/// after the LAST `)`). `None` on any read/parse failure — the
/// caller decides what an unreadable parent means.
fn current_parent_pid() -> Option<u32> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    let mut fields = after_comm.split_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse().ok()
}

/// Parent-death watchdog: returns when the parent PID differs
/// from `recorded_parent_pid` (reparenting means the spawner is
/// gone), or after `PARENT_READ_FAILURE_LIMIT` consecutive
/// unreadable checks. Each poll is bounded work; the loop itself
/// is bounded by the process lifetime — it exists only to end
/// that lifetime, and `main` aborts it on normal shutdown.
async fn watch_parent_death(recorded_parent_pid: u32) {
    let mut consecutive_failures: u32 = 0;
    loop {
        tokio::time::sleep(PARENT_POLL_INTERVAL).await;
        match current_parent_pid() {
            Some(ppid) if ppid == recorded_parent_pid => consecutive_failures = 0,
            Some(_) => return,
            None => {
                consecutive_failures += 1;
                if consecutive_failures >= PARENT_READ_FAILURE_LIMIT {
                    return;
                }
            }
        }
    }
}

fn main() -> anyhow::Result<()> {
    // The runtime is built by hand so its teardown is bounded.
    // Dropping a tokio runtime waits indefinitely for blocking
    // tasks, and the stdin reader is a blocking task: on the
    // parent-death path (stdin held open by a third process, so
    // no EOF ever arrives) a plain drop hangs forever with the
    // service already stopped — the process orphans at the very
    // last step (reproduced 2026-12-14: threads collapse to the
    // main thread parked in futex_wait plus the stdin thread in
    // pipe_read; the process exits only when stdin finally
    // EOFs). `shutdown_timeout` caps the wait at
    // `SHUTDOWN_DEADLINE`; surviving blocking threads are
    // detached and die with the process.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building tokio runtime")?;
    let result = runtime.block_on(run());
    runtime.shutdown_timeout(SHUTDOWN_DEADLINE);
    result
}

async fn run() -> anyhow::Result<()> {
    let launch = parse_launch_args()?;
    let config_path = launch.config_path;
    let mut config =
        Config::load(&config_path).with_context(|| format!("loading {}", config_path.display()))?;
    // Tool-surface profile resolution (D-934), highest
    // precedence first: `--profile`, then
    // `$SEAHAWK_TOOL_PROFILE`, then the config file's
    // `tool_profile` (already parsed into `config`; default
    // `core`). A malformed selector at any layer is a startup
    // error — fail-closed, never a silent fallback.
    if let Ok(spec) = std::env::var("SEAHAWK_TOOL_PROFILE")
        && !spec.is_empty()
    {
        config.tool_profile = seahawk::profile::ToolProfile::parse(&spec)
            .map_err(|e| anyhow::anyhow!("SEAHAWK_TOOL_PROFILE: {e}"))?;
    }
    if let Some(spec) = &launch.profile {
        config.tool_profile = seahawk::profile::ToolProfile::parse(spec)
            .map_err(|e| anyhow::anyhow!("--profile: {e}"))?;
    }
    let config = Arc::new(config);
    let oplog = Arc::new(
        OpLog::open(&config.oplog_path)
            .with_context(|| format!("opening op log {}", config.oplog_path.display()))?,
    );
    let downstream = Arc::new(Downstream::new(
        &config.downstream_url,
        config.downstream_timeout_secs,
    )?);
    let server = SeahawkServer::new(config.clone(), downstream, oplog.clone());

    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    let ordering = Arc::new(Ordering::new());
    let (sdk_side, guard_side) = tokio::io::duplex(64 * 1024);
    let (read_half, write_half) = tokio::io::split(guard_side);
    let auth = Arc::new(GuardAuth {
        agent_token_digest: config.agent_token_digest,
        require_token_for_list: config.require_token_for_list,
        oplog: oplog.clone(),
    });
    tokio::spawn(pump_responses(read_half, ordering.clone(), stdout.clone()));
    let guard_handle = tokio::spawn(guard_incoming(
        tokio::io::stdin(),
        write_half,
        ordering,
        stdout,
        auth,
    ));
    // Record the parent that spawned us, before the service
    // starts: the watchdog compares against this for the whole
    // run. If the parent is unreadable at startup the watchdog
    // stays off (a blind watchdog must not kill a healthy
    // broker); stdin EOF still ends the process via the guard.
    let recorded_parent_pid = current_parent_pid();
    // Parent-death signal, level-triggered (a `watch` flag) so
    // every lifecycle race below observes it regardless of when
    // it fires — including while `serve()` is still starting.
    let (parent_dead_tx, mut parent_dead_rx) = tokio::sync::watch::channel(false);
    if let Some(ppid) = recorded_parent_pid {
        tokio::spawn(async move {
            watch_parent_death(ppid).await;
            eprintln!("seahawk: parent process gone; signalling shutdown");
            let _ = parent_dead_tx.send(true);
            // No exit backstop here by design: a task cannot
            // outlive runtime teardown (an earlier sleep-then-exit
            // backstop in this task provably never fired — teardown
            // dropped it first). The guarantee lives in `main`:
            // every path out of `run()` is bounded, and the
            // runtime shutdown that follows it is time-bounded.
        });
    }

    // Race service startup against parent death: a spawner that
    // dies during the handshake must not strand a half-started
    // broker (returning here ends the process at once).
    let service = tokio::select! {
        started = server.serve(sdk_side) => {
            started.context("seahawk service failed to start")?
        }
        Ok(_) = parent_dead_rx.wait_for(|dead| *dead) => {
            return Ok(());
        }
    };
    let service_token = service.cancellation_token();
    let mut service_handle = tokio::spawn(async move { service.waiting().await });

    // Lifecycle race: the service ends on its own (client
    // shutdown/exit, transport close), or a lifecycle event —
    // the guard task finishing (stdin EOF) or the parent dying —
    // forces a bounded orderly shutdown.
    let lifecycle = async move {
        tokio::select! {
            _ = guard_handle => {}
            Ok(_) = parent_dead_rx.wait_for(|dead| *dead) => {}
        }
    };
    tokio::pin!(lifecycle);
    tokio::select! {
        joined = &mut service_handle => {
            joined.context("seahawk service task panicked")?
                .context("seahawk service error")?;
        }
        () = &mut lifecycle => {
            eprintln!("seahawk: lifecycle event in main, cancelling service");
            service_token.cancel();
            match tokio::time::timeout(SHUTDOWN_DEADLINE, service_handle).await {
                Ok(joined) => {
                    joined.context("seahawk service task panicked")?
                        .context("seahawk service error")?;
                }
                Err(_elapsed) => {
                    // Deadline spent: return anyway; runtime
                    // teardown ends the process.
                    eprintln!(
                        "seahawk: service still stopping after {SHUTDOWN_DEADLINE:?}; exiting"
                    );
                }
            }
        }
    }
    Ok(())
}
