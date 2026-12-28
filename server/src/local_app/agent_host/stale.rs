//! Detects and stops Agent Host daemons that stream turns over HTTP/2.

use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use parking_lot::RwLock;
use serde::Serialize;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use tokio_util::sync::CancellationToken;

use super::{endpoint::Endpoint, shutdown::stop_idle_daemons};
use crate::{Error, Result};

/// T3 covers the window in which the user restarts Cursor and its daemon comes
/// back, then stops polling: later turns are caught by the proxy (R1) instead.
const SCAN_WINDOW: Duration = Duration::from_secs(15 * 60);
const SCAN_INTERVAL: Duration = Duration::from_secs(30);
/// T4 watches the two minutes after a stop, because a window that is opened
/// again starts the daemon again.
const WATCH_WINDOW: Duration = Duration::from_secs(2 * 60);
const WATCH_INTERVAL: Duration = Duration::from_secs(10);
/// The same question every five minutes is enough: a daemon that stays cannot be
/// fixed by answering the dialog again.
const PROMPT_THROTTLE: Duration = Duration::from_secs(5 * 60);
/// Closing is graceful, so a window that asks about unsaved work keeps the run
/// waiting. Past the timeout the run aborts instead of force killing Cursor.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_POLL: Duration = Duration::from_secs(1);
/// A daemon with a running turn answers busy; the stop retries until it is idle,
/// and a minute is enough for that in practice.
const STOP_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// The stop the user confirmed plus one watch retry; a third daemon needs the
/// user to restart Cursor, because something else keeps starting it.
const MAX_STOPS: usize = 2;

/// The daemon reports its listening endpoint with this scheme.
const ENDPOINT_SCHEME: &str = "unix://";
/// Cursor names its daemon pipes after this prefix on every installation.
#[cfg(any(windows, test))]
const WINDOWS_PIPE_PREFIX: &str = r"\\.\pipe\grok-build-desktop-";
/// Cursor keeps every daemon root under this directory, including the nightly
/// directory and the per-backend children.
#[cfg(any(unix, test))]
const UNIX_ROOT: &str = ".grok";
/// The daemon root directories start with this stem.
const UNIX_DAEMON_STEM: &str = "agent-host-daemon";

/// What the control API reports as `stop_phase` and what drives the dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopPhase {
    /// No question is open and no stop is running.
    #[default]
    Idle,
    /// The dialog is asking whether Cursor may close.
    Prompted,
    /// Every Cursor window was asked to close.
    Closing,
    /// The daemon is being stopped through its endpoint.
    Stopping,
    /// The daemon is stopped; the user opens Cursor again.
    Done,
    /// The run gave up; `last_stop` carries the cause.
    Failed,
}

/// Why a run was started; reported as `last_stop.reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// T1: the supervisor started with the application.
    Startup,
    /// T2: the supervisor restarted because takeover or the guard was toggled.
    Toggle,
    /// T3: the periodic scan inside the startup window.
    Periodic,
    /// T4: the watch after a stop.
    Watch,
    /// R1: the proxy rejected a bidi `Run`.
    RunObserved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopResult {
    Done,
    Failed,
}

/// The outcome of the last run, for the dialog and for diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LastStop {
    /// Unix epoch milliseconds, as in the other control API timestamps.
    pub at: i64,
    pub result: StopResult,
    pub reason: StopReason,
    /// The cause the dialog shows after a failure.
    pub error: Option<String>,
}

/// The stale-daemon fields of `AgentHostStatus`.
///
/// The supervisor loop keeps this behind its own lock, so the control API can
/// read the phase and accept a confirmation while a running stop holds the loop
/// for up to a minute.
#[derive(Clone, Debug, Default)]
pub(super) struct StaleDaemonStatus {
    pub http2: bool,
    pub pid: Option<u32>,
    pub phase: StopPhase,
    pub last_stop: Option<LastStop>,
    /// What raised the open prompt; the dialog names it and a run records it as
    /// `last_stop.reason`. Answered prompts clear it.
    pub prompt_reason: Option<StopReason>,
    /// When the current closing or stopping phase began; the dialog shows the
    /// elapsed seconds against its timeout.
    pub phase_started_at: Option<i64>,
    /// Stop attempts made by the current stopping phase; the dialog counts them.
    pub attempt: u32,
    /// When the prompt last appeared; the throttle anchor.
    prompted_at: Option<Instant>,
}

/// A process as the detector reads it. Only node and Cursor processes are kept,
/// so a scan copies a handful of command lines instead of every one.
struct ObservedProcess {
    pid: u32,
    name: String,
    command: Vec<String>,
    exe: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessKind {
    Node,
    Cursor,
}

/// A daemon that listens on an endpoint inside Cursor's namespace.
#[derive(Clone, Debug)]
struct Daemon {
    pid: u32,
    endpoint: Endpoint,
    /// The daemon launched with `--http-compatibility http1.1`, so its turns use
    /// the RPCs BYOK routes.
    http1_1: bool,
}

impl Daemon {
    /// Without `http1.1` the daemon streams every turn over HTTP/2 bidi `Run`,
    /// which the local proxy rejects with a Connect error before upstream.
    fn risky(&self) -> bool {
        !self.http1_1
    }
}

enum StopOutcome {
    Stopped,
    Failed(String),
    Cancelled,
}

enum Wait {
    Closed,
    Survived(Vec<u32>),
    Cancelled,
}

/// Schedules detection and runs the stop the user confirmed.
///
/// The supervisor owns the only instance and advances it once per tick, so the
/// control API never touches the schedule: it sets the phase through [`confirm`]
/// and [`dismiss`], and the loop acts on that phase.
pub(super) struct StaleDaemonGuard {
    status: Arc<RwLock<StaleDaemonStatus>>,
    /// Whether the first check of this supervisor came from T1 or T2.
    first_reason: StopReason,
    first_scan: bool,
    next_scan_at: Instant,
    scan_until: Instant,
    watch_until: Option<Instant>,
    /// Completed stop runs in the current cycle, bounded by [`MAX_STOPS`].
    stops: usize,
}

impl StaleDaemonGuard {
    pub(super) fn new(started_at: Instant, first_reason: StopReason) -> Self {
        Self {
            status: Arc::new(RwLock::new(StaleDaemonStatus::default())),
            first_reason,
            first_scan: true,
            // T1 and T2 ask immediately, so the first tick scans.
            next_scan_at: started_at,
            scan_until: started_at + SCAN_WINDOW,
            watch_until: None,
            stops: 0,
        }
    }

    /// The handle the supervisor publishes and the control API writes through.
    pub(super) fn status_handle(&self) -> Arc<RwLock<StaleDaemonStatus>> {
        self.status.clone()
    }

    /// One supervisor tick: consume the proxy observation, then either continue a
    /// confirmed stop or run the next scan when it is due.
    pub(super) async fn tick(
        &mut self,
        now: Instant,
        run_observed: &AtomicBool,
        cancel: &CancellationToken,
    ) {
        if run_observed.swap(false, Ordering::Relaxed) {
            // R1: a bidi `Run` proves the daemon serving that window is not
            // http1.1. The proxy only publishes the risk; the user decides.
            let pid = self.status.read().pid;
            self.risk(now, StopReason::RunObserved, pid);
        }
        let closing = self.status.read().phase == StopPhase::Closing;
        if closing {
            self.run_stop(cancel).await;
            return;
        }
        if !self.scan_due(now) {
            return;
        }
        let reason = self.scan_reason(now);
        self.first_scan = false;
        self.next_scan_at = now + scan_interval(reason);
        let daemons = risky_daemons(&observations());
        if self.record_scan(now, reason, &daemons) {
            self.stop(now, reason, cancel).await;
        }
    }

    fn scan_due(&self, now: Instant) -> bool {
        now >= self.next_scan_at && (now < self.scan_until || self.watch_active(now))
    }

    fn watch_active(&self, now: Instant) -> bool {
        self.watch_until.is_some_and(|until| now < until)
    }

    fn scan_reason(&self, now: Instant) -> StopReason {
        if self.watch_active(now) {
            StopReason::Watch
        } else if self.first_scan {
            self.first_reason
        } else {
            StopReason::Periodic
        }
    }

    /// The trigger recorded for a run the user confirmed.
    fn stop_reason(&self) -> StopReason {
        self.status
            .read()
            .prompt_reason
            .unwrap_or(StopReason::Periodic)
    }

    /// Publishes a risk and asks, unless the throttle already asked.
    fn risk(&mut self, now: Instant, reason: StopReason, pid: Option<u32>) {
        let prompt_due = self.prompt_due(now);
        let mut status = self.status.write();
        status.http2 = true;
        status.pid = pid.or(status.pid);
        // A run that is closing or stopping owns the phase; the dialog must not
        // replace its progress with a question.
        if prompt_due
            && matches!(
                status.phase,
                StopPhase::Idle | StopPhase::Done | StopPhase::Failed
            )
        {
            status.phase = StopPhase::Prompted;
            status.prompted_at = Some(now);
            status.phase_started_at = None;
            status.attempt = 0;
            // Only the check that opened the dialog describes it: a later check
            // that finds the same daemon does not relabel the open question.
            status.prompt_reason = Some(reason);
        }
    }

    fn prompt_due(&self, now: Instant) -> bool {
        self.status
            .read()
            .prompted_at
            .is_none_or(|at| now.saturating_duration_since(at) >= PROMPT_THROTTLE)
    }

    /// A scan that found no risky daemon clears the risk, so a daemon that now
    /// launches with `http1.1` stops prompting.
    fn clear_risk(&mut self) {
        let mut status = self.status.write();
        status.http2 = false;
        status.pid = None;
        if status.phase == StopPhase::Prompted {
            status.phase = StopPhase::Idle;
            status.prompt_reason = None;
            status.phase_started_at = None;
            status.attempt = 0;
        }
    }

    /// Applies what a scan found and reports whether the daemon must be stopped
    /// now. Only the watch stops on its own; every other trigger asks first.
    fn record_scan(&mut self, now: Instant, reason: StopReason, daemons: &[Daemon]) -> bool {
        if reason != StopReason::Watch {
            match daemons.first() {
                Some(daemon) => self.risk(now, reason, Some(daemon.pid)),
                None => self.clear_risk(),
            }
            return false;
        }
        let Some(daemon) = daemons.first() else {
            return false;
        };
        {
            let mut status = self.status.write();
            status.http2 = true;
            status.pid = Some(daemon.pid);
        }
        if self.stops >= MAX_STOPS {
            self.finish(
                StopResult::Failed,
                StopReason::Watch,
                Some(format!(
                    "the Agent Host daemon restarted after {MAX_STOPS} stops; open Cursor again to relaunch it with HTTP/1.1"
                )),
            );
            return false;
        }
        {
            let mut status = self.status.write();
            status.phase = StopPhase::Stopping;
            status.phase_started_at = Some(chrono::Utc::now().timestamp_millis());
            status.attempt = 0;
        }
        true
    }

    /// Applies the close result and reports whether the run may stop the daemon.
    /// A window that stayed open aborts the run: it would start the daemon again
    /// right after the stop, and the user's unsaved work must not be lost.
    fn record_close(&mut self, reason: StopReason, survivors: &[u32]) -> bool {
        if survivors.is_empty() {
            let mut status = self.status.write();
            status.phase = StopPhase::Stopping;
            status.phase_started_at = Some(chrono::Utc::now().timestamp_millis());
            status.attempt = 0;
            return true;
        }
        let pids = survivors
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        self.finish(
            StopResult::Failed,
            reason,
            Some(format!("Cursor did not close: pid {pids}")),
        );
        false
    }

    fn record_stop(&mut self, now: Instant, reason: StopReason, outcome: StopOutcome) {
        match outcome {
            StopOutcome::Stopped => {
                self.stops += 1;
                {
                    let mut status = self.status.write();
                    status.http2 = false;
                    status.pid = None;
                }
                self.finish(StopResult::Done, reason, None);
                // The user opens Cursor again; watch the daemon it starts.
                self.watch_until = Some(now + WATCH_WINDOW);
                self.next_scan_at = now + WATCH_INTERVAL;
            }
            StopOutcome::Failed(error) => self.finish(StopResult::Failed, reason, Some(error)),
            StopOutcome::Cancelled => {}
        }
    }

    fn finish(&mut self, result: StopResult, reason: StopReason, error: Option<String>) {
        let mut status = self.status.write();
        status.last_stop = Some(LastStop {
            at: chrono::Utc::now().timestamp_millis(),
            result,
            reason,
            error,
        });
        status.phase = match result {
            StopResult::Done => StopPhase::Done,
            StopResult::Failed => StopPhase::Failed,
        };
        status.phase_started_at = None;
        status.attempt = 0;
        // The question is answered; its trigger belongs to `last_stop` now.
        status.prompt_reason = None;
    }

    /// The close phase the user confirmed, followed by the stop it enables.
    async fn run_stop(&mut self, cancel: &CancellationToken) {
        let reason = self.stop_reason();
        // A confirmed run starts a new cycle: the previous watch and stop budget
        // belong to the daemon that was already handled.
        self.stops = 0;
        self.watch_until = None;
        let pids = cursor_mains(&observations())
            .values()
            .flatten()
            .copied()
            .collect::<Vec<_>>();
        let survivors = if pids.is_empty() {
            // Cursor is already closed; only its daemon is left.
            Vec::new()
        } else {
            if let Err(error) = request_quit(&pids).await {
                self.finish(StopResult::Failed, reason, Some(error));
                return;
            }
            match wait_for_cursor_exit(&pids, Instant::now() + CLOSE_TIMEOUT, cancel).await {
                Wait::Closed => Vec::new(),
                Wait::Survived(survivors) => survivors,
                Wait::Cancelled => return,
            }
        };
        if !self.record_close(reason, &survivors) {
            return;
        }
        self.stop(Instant::now(), reason, cancel).await;
    }

    async fn stop(&mut self, now: Instant, reason: StopReason, cancel: &CancellationToken) {
        let outcome =
            stop_daemons(self.status.as_ref(), cancel, Instant::now() + STOP_TIMEOUT).await;
        self.record_stop(now, reason, outcome);
    }
}

/// The user accepted the prompt. The loop performs the close on its next tick,
/// so this only flips the phase it acts on.
pub(super) fn confirm(status: &RwLock<StaleDaemonStatus>) -> Result<()> {
    let mut status = status.write();
    match status.phase {
        // A running stop cannot be cancelled and must not be restarted.
        StopPhase::Closing | StopPhase::Stopping => Ok(()),
        _ if status.http2 => {
            status.phase = StopPhase::Closing;
            status.phase_started_at = Some(chrono::Utc::now().timestamp_millis());
            status.attempt = 0;
            Ok(())
        }
        _ => Err(Error::Config(
            "no HTTP/2 Agent Host daemon is running to stop".into(),
        )),
    }
}

/// "Later": the dialog closes and the throttle starts, so the next question waits
/// five minutes even while the daemon stays.
pub(super) fn dismiss(status: &RwLock<StaleDaemonStatus>, now: Instant) {
    let mut status = status.write();
    if matches!(status.phase, StopPhase::Closing | StopPhase::Stopping) {
        return;
    }
    status.phase = StopPhase::Idle;
    status.prompted_at = Some(now);
    status.prompt_reason = None;
    status.phase_started_at = None;
    status.attempt = 0;
}

fn scan_interval(reason: StopReason) -> Duration {
    // The watch looks every ten seconds; every other trigger shares the periodic
    // half minute.
    if reason == StopReason::Watch {
        WATCH_INTERVAL
    } else {
        SCAN_INTERVAL
    }
}

/// Reads the process table once.
fn observations() -> Vec<ObservedProcess> {
    let mut system = match System::new() {
        Ok(system) => system,
        Err(error) => {
            tracing::warn!(%error, "could not read the process table");
            return Vec::new();
        }
    };
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        // `refresh_processes` leaves the command line unread, and the command
        // line is what identifies a daemon.
        ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_exe(UpdateKind::OnlyIfNotSet),
    );
    system
        .processes()
        .iter()
        .filter_map(|(pid, process)| {
            let name = process.name().to_string_lossy().into_owned();
            process_kind(&name)?;
            Some(ObservedProcess {
                pid: pid.as_u32(),
                name,
                command: process
                    .cmd()
                    .iter()
                    .map(|argument| argument.to_string_lossy().into_owned())
                    .collect(),
                exe: process.exe().map(PathBuf::from),
            })
        })
        .collect()
}

/// Matches the executable without the Windows extension and without case,
/// because the three platforms name the same processes `node`/`node.exe` and
/// `Cursor`/`cursor`.
fn process_kind(name: &str) -> Option<ProcessKind> {
    match name
        .strip_suffix(".exe")
        .unwrap_or(name)
        .to_ascii_lowercase()
        .as_str()
    {
        "node" => Some(ProcessKind::Node),
        "cursor" => Some(ProcessKind::Cursor),
        _ => None,
    }
}

/// Cursor starts its daemon as `node <install>/.../agent-host-daemon/.../daemon.cjs
/// --listen unix://<endpoint>`. Requiring both path fragments keeps an unrelated
/// `daemon.cjs` out, and the endpoint check keeps another product's daemon out.
fn daemon_from(process: &ObservedProcess) -> Option<Daemon> {
    if process_kind(&process.name) != Some(ProcessKind::Node) {
        return None;
    }
    let script = process
        .command
        .iter()
        .find(|argument| argument.ends_with("daemon.cjs"))?;
    if !script.contains(UNIX_DAEMON_STEM) {
        return None;
    }
    let endpoint = endpoint_from_listen(flag_value(&process.command, "--listen")?)?;
    Some(Daemon {
        pid: process.pid,
        endpoint,
        http1_1: flag_value(&process.command, "--http-compatibility")
            .is_some_and(|value| value.eq_ignore_ascii_case("http1.1")),
    })
}

/// Every daemon that serves Cursor's namespace and cannot serve BYOK turns, in
/// pid order so the reported pid is stable between scans.
fn risky_daemons(processes: &[ObservedProcess]) -> Vec<Daemon> {
    let mut daemons = processes
        .iter()
        .filter_map(daemon_from)
        .filter(Daemon::risky)
        .collect::<Vec<_>>();
    daemons.sort_by_key(|daemon| daemon.pid);
    daemons
}

/// Reads `--flag value` and `--flag=value`.
fn flag_value<'a>(command: &'a [String], flag: &str) -> Option<&'a str> {
    let mut arguments = command.iter();
    while let Some(argument) = arguments.next() {
        if argument == flag {
            return arguments.next().map(String::as_str);
        }
        if let Some(value) = argument
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            return Some(value);
        }
    }
    None
}

/// Parses the `--listen` value. Endpoints outside Cursor's own namespace are
/// rejected, so the guard never stops a daemon of another product.
fn endpoint_from_listen(value: &str) -> Option<Endpoint> {
    let value = value.trim();
    let path = value.strip_prefix(ENDPOINT_SCHEME).unwrap_or(value);
    #[cfg(windows)]
    {
        windows_pipe_in_namespace(path).then(|| Endpoint::Pipe(PathBuf::from(path)))
    }
    #[cfg(unix)]
    {
        unix_socket_in_namespace(path, &dirs::home_dir()?)
            .then(|| Endpoint::Unix(PathBuf::from(path)))
    }
}

/// A daemon pipe is only Cursor's when it uses Cursor's pipe prefix.
#[cfg(any(windows, test))]
fn windows_pipe_in_namespace(value: &str) -> bool {
    value.len() > WINDOWS_PIPE_PREFIX.len() && value.starts_with(WINDOWS_PIPE_PREFIX)
}

/// A daemon socket is only Cursor's when it lives under `~/.grok/agent-host-daemon*`,
/// which also covers the nightly root and the per-backend children below it.
#[cfg(any(unix, test))]
fn unix_socket_in_namespace(value: &str, home: &std::path::Path) -> bool {
    let Ok(relative) = std::path::Path::new(value).strip_prefix(home.join(UNIX_ROOT)) else {
        return false;
    };
    matches!(
        relative.components().next(),
        Some(std::path::Component::Normal(directory))
            if directory.to_string_lossy().starts_with(UNIX_DAEMON_STEM)
    )
}

/// Cursor windows grouped by executable. Every installation runs its own main
/// process and all of them close, because the daemon is shared by all of them.
fn cursor_mains(processes: &[ObservedProcess]) -> BTreeMap<PathBuf, Vec<u32>> {
    let mut groups: BTreeMap<PathBuf, Vec<u32>> = BTreeMap::new();
    for process in processes {
        if process_kind(&process.name) != Some(ProcessKind::Cursor) {
            continue;
        }
        // Electron marks renderer, GPU and utility processes with `--type=`;
        // only the process without it owns the windows.
        if process
            .command
            .iter()
            .any(|argument| argument.starts_with("--type="))
        {
            continue;
        }
        groups
            .entry(process.exe.clone().unwrap_or_default())
            .or_default()
            .push(process.pid);
    }
    for pids in groups.values_mut() {
        pids.sort_unstable();
    }
    groups
}

/// Which of `pids` are still running.
fn running(pids: &[u32]) -> Vec<u32> {
    let mut system = match System::new() {
        Ok(system) => system,
        Err(error) => {
            tracing::warn!(%error, "could not read the process table");
            return pids.to_vec();
        }
    };
    system.refresh_processes(ProcessesToUpdate::All, true);
    pids.iter()
        .copied()
        .filter(|pid| system.process(sysinfo::Pid::from_u32(*pid)).is_some())
        .collect()
}

/// Keeps each helper from flashing a console while the dialog is open.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Asks every Cursor window to close. The platforms use their own quit command
/// so the windows can still ask about unsaved work; a failure to run it aborts
/// the run rather than falling back to a kill.
#[cfg(windows)]
async fn request_quit(pids: &[u32]) -> std::result::Result<(), String> {
    // Without `/F` taskkill posts the window close message, which is what a
    // graceful quit needs.
    for pid in pids {
        let status = tokio::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .await
            .map_err(|error| format!("run taskkill for pid {pid}: {error}"))?;
        if !status.success() {
            // The window may have closed between the scan and the command; the
            // wait after this decides, so this is only worth a note.
            tracing::debug!(pid, "taskkill did not accept the close request");
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
async fn request_quit(_pids: &[u32]) -> std::result::Result<(), String> {
    // AppleScript quits every Cursor installation, including one that the scan
    // might have missed by name.
    let status = tokio::process::Command::new("osascript")
        .args(["-e", "tell application \"Cursor\" to quit"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .map_err(|error| format!("run osascript: {error}"))?;
    if !status.success() {
        return Err("osascript could not quit Cursor".into());
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn request_quit(pids: &[u32]) -> std::result::Result<(), String> {
    // SIGTERM is Cursor's own shutdown request; Linux has no desktop-wide quit
    // command.
    for pid in pids {
        let status = tokio::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .map_err(|error| format!("run kill for pid {pid}: {error}"))?;
        if !status.success() {
            tracing::debug!(pid, "kill did not accept the terminate request");
        }
    }
    Ok(())
}

async fn wait_for_cursor_exit(pids: &[u32], deadline: Instant, cancel: &CancellationToken) -> Wait {
    loop {
        let survivors = running(pids);
        if survivors.is_empty() {
            return Wait::Closed;
        }
        if Instant::now() >= deadline {
            return Wait::Survived(survivors);
        }
        tokio::select! {
            _ = tokio::time::sleep(CLOSE_POLL) => {}
            _ = cancel.cancelled() => return Wait::Cancelled,
        }
    }
}

/// Stops every risky daemon through its own endpoint, retrying while the daemon
/// is busy. The endpoint comes from the command line, so the stop does not depend
/// on BYOK's own root discovery.
async fn stop_daemons(
    status: &RwLock<StaleDaemonStatus>,
    cancel: &CancellationToken,
    deadline: Instant,
) -> StopOutcome {
    loop {
        let endpoints = risky_daemons(&observations())
            .into_iter()
            .map(|daemon| daemon.endpoint)
            .collect::<Vec<_>>();
        if endpoints.is_empty() {
            return StopOutcome::Stopped;
        }
        {
            let mut status = status.write();
            status.attempt = status.attempt.saturating_add(1);
        }
        let summary = stop_idle_daemons(&endpoints, &HashSet::new(), cancel).await;
        if summary.cancelled {
            return StopOutcome::Cancelled;
        }
        if summary.stopped == endpoints.len() {
            return StopOutcome::Stopped;
        }
        if Instant::now() >= deadline {
            let error = summary
                .errors
                .first()
                .map(|(endpoint, error)| format!("{}: {error}", endpoint.display()))
                .unwrap_or_else(|| {
                    "the Agent Host daemon stayed busy; finish or cancel its turns and try again"
                        .into()
                });
            return StopOutcome::Failed(error);
        }
        tokio::select! {
            _ = tokio::time::sleep(STOP_RETRY_INTERVAL) => {}
            _ = cancel.cancelled() => return StopOutcome::Cancelled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The endpoint a Cursor daemon of this platform reports for `name`.
    fn listen(name: &str) -> String {
        #[cfg(unix)]
        let _ = name;
        #[cfg(windows)]
        {
            format!(r"unix://{WINDOWS_PIPE_PREFIX}user-{name}")
        }
        #[cfg(unix)]
        {
            format!(
                "unix://{}/{UNIX_ROOT}/{UNIX_DAEMON_STEM}/daemon.sock",
                dirs::home_dir().unwrap().display()
            )
        }
    }

    /// An endpoint that is not Cursor's, on either platform.
    fn foreign_listen() -> String {
        #[cfg(windows)]
        {
            r"unix://\\.\pipe\another-product-daemon".to_owned()
        }
        #[cfg(unix)]
        {
            "unix:///tmp/another-product/daemon.sock".to_owned()
        }
    }

    fn daemon_process(endpoint: &str, compatibility: Option<&str>) -> ObservedProcess {
        let mut command = vec![
            "node".into(),
            "/opt/cursor/resources/app/extensions/cursor-agent-host/dist/agent-host-daemon/dist/bin/daemon.cjs".into(),
            "--listen".into(),
            endpoint.into(),
        ];
        if let Some(value) = compatibility {
            command.push("--http-compatibility".into());
            command.push(value.into());
        }
        ObservedProcess {
            pid: 42,
            name: "node.exe".into(),
            command,
            exe: None,
        }
    }

    fn cursor_process(pid: u32, exe: &str, arguments: &[&str]) -> ObservedProcess {
        let name = std::path::Path::new(exe)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut command = vec![exe.to_owned()];
        command.extend(arguments.iter().map(|argument| argument.to_string()));
        ObservedProcess {
            pid,
            name,
            command,
            exe: Some(PathBuf::from(exe)),
        }
    }

    fn risky_daemon() -> Daemon {
        daemon_from(&daemon_process(&listen("stable-0123"), None)).unwrap()
    }

    fn guard(started_at: Instant) -> StaleDaemonGuard {
        StaleDaemonGuard::new(started_at, StopReason::Startup)
    }

    fn snapshot(guard: &StaleDaemonGuard) -> StaleDaemonStatus {
        guard.status.read().clone()
    }

    #[test]
    fn a_daemon_without_the_compatibility_flag_streams_http2_turns() {
        let daemon = daemon_from(&daemon_process(&listen("stable-0123"), None)).unwrap();
        assert!(daemon.risky());
        assert_eq!(daemon.pid, 42);
    }

    #[test]
    fn the_http1_1_compatibility_flag_removes_the_risk() {
        let daemon = daemon_from(&daemon_process(&listen("stable-0123"), Some("http1.1"))).unwrap();
        assert!(!daemon.risky());
    }

    #[test]
    fn http1_0_is_not_a_safe_compatibility_mode() {
        let daemon = daemon_from(&daemon_process(&listen("stable-0123"), Some("http1.0"))).unwrap();
        assert!(daemon.risky());
    }

    #[test]
    fn a_daemon_outside_the_cursor_endpoint_namespace_is_ignored() {
        assert!(daemon_from(&daemon_process(&foreign_listen(), None)).is_none());
    }

    #[test]
    fn a_daemon_cjs_outside_the_agent_host_directory_is_ignored() {
        let mut process = daemon_process(&listen("stable-0123"), None);
        process.command[1] = "/opt/other/daemon.cjs".into();
        assert!(daemon_from(&process).is_none());
    }

    #[test]
    fn a_node_process_that_only_writes_daemon_cjs_is_ignored() {
        let process = ObservedProcess {
            pid: 7,
            name: "node".into(),
            command: vec![
                "node".into(),
                "server.js".into(),
                "--log".into(),
                "daemon.cjs".into(),
            ],
            exe: None,
        };
        assert!(daemon_from(&process).is_none());
    }

    #[test]
    fn a_cursor_pipe_is_in_the_namespace() {
        assert!(windows_pipe_in_namespace(&format!(
            r"{WINDOWS_PIPE_PREFIX}user-2eec2d7b8524"
        )));
    }

    #[test]
    fn another_products_pipe_is_not_in_the_namespace() {
        assert!(!windows_pipe_in_namespace(r"\\.\pipe\other-product-0123"));
        assert!(!windows_pipe_in_namespace(WINDOWS_PIPE_PREFIX));
    }

    #[test]
    fn a_daemon_socket_below_the_cursor_directory_is_in_the_namespace() {
        let home = std::path::Path::new("/home/user");
        assert!(unix_socket_in_namespace(
            "/home/user/.grok/agent-host-daemon/daemon.sock",
            home
        ));
        // The nightly install and a per-backend child stay inside the namespace.
        assert!(unix_socket_in_namespace(
            "/home/user/.grok/agent-host-daemon-nightly/daemon.sock",
            home
        ));
        assert!(unix_socket_in_namespace(
            "/home/user/.grok/agent-host-daemon/backends/2eec2d7b8524/daemon.sock",
            home
        ));
    }

    #[test]
    fn a_socket_outside_the_cursor_directory_is_not_in_the_namespace() {
        let home = std::path::Path::new("/home/user");
        assert!(!unix_socket_in_namespace("/tmp/daemon.sock", home));
        assert!(!unix_socket_in_namespace(
            "/home/user/.grok/other-daemon/daemon.sock",
            home
        ));
        assert!(!unix_socket_in_namespace("/home/user", home));
    }

    #[test]
    fn cursor_windows_are_grouped_by_executable() {
        let processes = vec![
            cursor_process(10, "/opt/cursor/cursor", &[]),
            cursor_process(11, "/opt/cursor/cursor", &[]),
            cursor_process(12, "/opt/nightly/Cursor", &[]),
        ];
        let groups = cursor_mains(&processes);
        assert_eq!(groups.len(), 2);
        assert_eq!(
            groups[std::path::Path::new("/opt/cursor/cursor")],
            vec![10, 11]
        );
        assert_eq!(
            groups[std::path::Path::new("/opt/nightly/Cursor")],
            vec![12]
        );
    }

    #[test]
    fn cursor_helper_processes_are_not_windows() {
        let processes = vec![
            cursor_process(10, "/opt/cursor/cursor", &["--type=renderer"]),
            cursor_process(11, "/opt/cursor/cursor", &["--type=gpu-process"]),
        ];
        assert!(cursor_mains(&processes).is_empty());
    }

    #[test]
    fn the_cursor_executable_name_is_matched_without_case() {
        let processes = vec![cursor_process(10, "/opt/cursor", &[])];
        assert_eq!(cursor_mains(&processes).len(), 1);
    }

    #[test]
    fn a_scan_prompts_before_anything_is_closed() {
        let now = Instant::now();
        let mut guard = guard(now);
        assert!(!guard.record_scan(now, StopReason::Startup, &[risky_daemon()]));
        let status = snapshot(&guard);
        assert!(status.http2);
        assert_eq!(status.pid, Some(42));
        assert_eq!(status.phase, StopPhase::Prompted);
        // The dialog names the trigger; a first prompt has no `last_stop` yet.
        assert_eq!(status.prompt_reason, Some(StopReason::Startup));
        assert!(status.last_stop.is_none());
    }

    #[test]
    fn a_scan_without_a_risky_daemon_clears_the_risk() {
        let now = Instant::now();
        let mut guard = guard(now);
        guard.record_scan(now, StopReason::Startup, &[risky_daemon()]);
        guard.record_scan(now, StopReason::Periodic, &[]);
        let status = snapshot(&guard);
        assert!(!status.http2);
        assert_eq!(status.pid, None);
        assert_eq!(status.phase, StopPhase::Idle);
        assert_eq!(status.prompt_reason, None);
    }

    #[test]
    fn the_prompt_throttle_keeps_a_persistent_daemon_quiet_for_five_minutes() {
        let now = Instant::now();
        let mut guard = guard(now);
        guard.record_scan(now, StopReason::Startup, &[risky_daemon()]);
        assert_eq!(snapshot(&guard).phase, StopPhase::Prompted);
        dismiss(&guard.status, now);
        assert_eq!(snapshot(&guard).phase, StopPhase::Idle);
        assert_eq!(snapshot(&guard).prompt_reason, None);
        // A minute later the same daemon must not reopen the dialog.
        guard.record_scan(
            now + Duration::from_secs(60),
            StopReason::Periodic,
            &[risky_daemon()],
        );
        assert_eq!(snapshot(&guard).phase, StopPhase::Idle);
        assert_eq!(snapshot(&guard).prompt_reason, None);
        // Once the throttle is over, the same daemon asks again.
        guard.record_scan(
            now + PROMPT_THROTTLE + Duration::from_secs(1),
            StopReason::Periodic,
            &[risky_daemon()],
        );
        assert_eq!(snapshot(&guard).phase, StopPhase::Prompted);
        assert_eq!(snapshot(&guard).prompt_reason, Some(StopReason::Periodic));
    }

    #[test]
    fn confirming_a_prompt_starts_the_close_phase() {
        let now = Instant::now();
        let mut guard = guard(now);
        guard.record_scan(now, StopReason::Startup, &[risky_daemon()]);
        assert!(confirm(&guard.status).is_ok());
        assert_eq!(snapshot(&guard).phase, StopPhase::Closing);
    }

    #[test]
    fn confirming_without_a_risky_daemon_is_rejected() {
        let now = Instant::now();
        let guard = guard(now);
        assert!(matches!(confirm(&guard.status), Err(Error::Config(_))));
        assert_eq!(snapshot(&guard).phase, StopPhase::Idle);
    }

    #[test]
    fn a_running_stop_cannot_be_restarted_or_dismissed() {
        let now = Instant::now();
        let mut guard = guard(now);
        guard.record_scan(now, StopReason::Startup, &[risky_daemon()]);
        assert!(confirm(&guard.status).is_ok());
        assert!(guard.record_close(StopReason::Startup, &[]));
        assert_eq!(snapshot(&guard).phase, StopPhase::Stopping);
        assert!(confirm(&guard.status).is_ok());
        dismiss(&guard.status, now);
        assert_eq!(snapshot(&guard).phase, StopPhase::Stopping);
    }

    #[test]
    fn closing_every_window_moves_on_to_stopping_the_daemon() {
        let now = Instant::now();
        let mut guard = guard(now);
        guard.record_scan(now, StopReason::Startup, &[risky_daemon()]);
        assert!(guard.record_close(StopReason::Startup, &[]));
        assert_eq!(snapshot(&guard).phase, StopPhase::Stopping);
    }

    #[test]
    fn a_window_that_survives_the_close_aborts_before_the_daemon_is_stopped() {
        let now = Instant::now();
        let mut guard = guard(now);
        guard.record_scan(now, StopReason::Startup, &[risky_daemon()]);
        assert!(!guard.record_close(StopReason::Startup, &[7, 9]));
        let status = snapshot(&guard);
        assert_eq!(status.phase, StopPhase::Failed);
        let last_stop = status.last_stop.unwrap();
        assert_eq!(last_stop.result, StopResult::Failed);
        assert_eq!(last_stop.reason, StopReason::Startup);
        assert_eq!(
            last_stop.error.as_deref(),
            Some("Cursor did not close: pid 7, 9")
        );
        // The daemon is left running, so the risk stays published.
        assert!(status.http2);
    }

    #[test]
    fn a_stopped_daemon_is_done_and_watched_for_two_minutes() {
        let now = Instant::now();
        let mut guard = guard(now);
        guard.record_scan(now, StopReason::Startup, &[risky_daemon()]);
        assert!(guard.record_close(StopReason::Startup, &[]));
        guard.record_stop(now, StopReason::Startup, StopOutcome::Stopped);
        let status = snapshot(&guard);
        assert_eq!(status.phase, StopPhase::Done);
        assert!(!status.http2);
        assert_eq!(status.pid, None);
        assert_eq!(status.last_stop.unwrap().result, StopResult::Done);
        assert!(guard.watch_active(now + WATCH_WINDOW - Duration::from_secs(1)));
        assert!(!guard.watch_active(now + WATCH_WINDOW));
    }

    #[test]
    fn a_failed_stop_keeps_the_risk_and_reports_the_cause() {
        let now = Instant::now();
        let mut guard = guard(now);
        guard.record_scan(now, StopReason::Startup, &[risky_daemon()]);
        guard.record_stop(
            now,
            StopReason::Startup,
            StopOutcome::Failed("the Agent Host stayed busy".into()),
        );
        let status = snapshot(&guard);
        assert_eq!(status.phase, StopPhase::Failed);
        assert!(status.http2);
        assert_eq!(
            status.last_stop.unwrap().error.as_deref(),
            Some("the Agent Host stayed busy")
        );
        assert!(!guard.watch_active(now));
    }

    #[test]
    fn a_daemon_that_returns_during_the_watch_is_stopped_again() {
        let now = Instant::now();
        let mut guard = guard(now);
        guard.record_scan(now, StopReason::Startup, &[risky_daemon()]);
        guard.record_stop(now, StopReason::Startup, StopOutcome::Stopped);
        let later = now + WATCH_INTERVAL;
        assert!(guard.record_scan(later, StopReason::Watch, &[risky_daemon()]));
        assert_eq!(snapshot(&guard).phase, StopPhase::Stopping);
    }

    #[test]
    fn a_third_daemon_appearance_fails_the_watch_instead_of_stopping_again() {
        let now = Instant::now();
        let mut guard = guard(now);
        guard.record_scan(now, StopReason::Startup, &[risky_daemon()]);
        guard.record_stop(now, StopReason::Startup, StopOutcome::Stopped);
        let first_watch = now + WATCH_INTERVAL;
        assert!(guard.record_scan(first_watch, StopReason::Watch, &[risky_daemon()]));
        guard.record_stop(first_watch, StopReason::Watch, StopOutcome::Stopped);
        let second_watch = first_watch + WATCH_INTERVAL;
        assert!(!guard.record_scan(second_watch, StopReason::Watch, &[risky_daemon()]));
        let status = snapshot(&guard);
        assert_eq!(status.phase, StopPhase::Failed);
        let last_stop = status.last_stop.unwrap();
        assert_eq!(last_stop.result, StopResult::Failed);
        assert_eq!(last_stop.reason, StopReason::Watch);
        assert!(last_stop
            .error
            .as_deref()
            .is_some_and(|error| error.contains("restarted after 2 stops")));
    }

    #[test]
    fn scans_run_immediately_then_only_inside_the_startup_window() {
        let now = Instant::now();
        let guard = guard(now);
        assert!(guard.scan_due(now));
        assert!(!guard.scan_due(now + SCAN_WINDOW));
    }

    #[test]
    fn the_watch_scans_every_ten_seconds_beyond_the_startup_window() {
        let now = Instant::now();
        let mut guard = guard(now);
        guard.scan_until = now;
        guard.record_stop(now, StopReason::Startup, StopOutcome::Stopped);
        assert_eq!(guard.next_scan_at, now + WATCH_INTERVAL);
        assert!(!guard.scan_due(now + WATCH_INTERVAL - Duration::from_secs(1)));
        assert!(guard.scan_due(now + WATCH_INTERVAL));
        assert_eq!(guard.scan_reason(now + WATCH_INTERVAL), StopReason::Watch);
        assert!(!guard.scan_due(now + WATCH_WINDOW));
    }

    #[test]
    fn a_run_observed_risk_reports_the_run_observed_reason() {
        let now = Instant::now();
        let mut guard = guard(now);
        guard.risk(now, StopReason::RunObserved, None);
        assert_eq!(guard.stop_reason(), StopReason::RunObserved);
        assert_eq!(snapshot(&guard).phase, StopPhase::Prompted);
        assert_eq!(
            snapshot(&guard).prompt_reason,
            Some(StopReason::RunObserved)
        );
        assert!(snapshot(&guard).http2);
    }

    #[test]
    fn an_answered_prompt_clears_its_reason_and_keeps_it_in_the_last_stop() {
        let now = Instant::now();
        let mut guard = guard(now);
        guard.risk(now, StopReason::RunObserved, None);
        assert!(guard.record_close(StopReason::RunObserved, &[]));
        guard.record_stop(now, StopReason::RunObserved, StopOutcome::Stopped);
        let status = snapshot(&guard);
        assert_eq!(status.phase, StopPhase::Done);
        assert_eq!(status.prompt_reason, None);
        assert_eq!(status.last_stop.unwrap().reason, StopReason::RunObserved);
    }

    #[test]
    fn the_first_scan_reports_the_toggle_reason() {
        let started = Instant::now();
        let guard = StaleDaemonGuard::new(started, StopReason::Toggle);
        assert_eq!(guard.scan_reason(started), StopReason::Toggle);
    }

    #[test]
    fn stop_phases_serialize_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&StopPhase::Prompted).unwrap(),
            "\"prompted\""
        );
        assert_eq!(serde_json::to_string(&StopPhase::Idle).unwrap(), "\"idle\"");
    }

    #[test]
    fn a_last_stop_reports_the_time_result_reason_and_cause() {
        let last_stop = LastStop {
            at: 1_766_000_000_000,
            result: StopResult::Failed,
            reason: StopReason::RunObserved,
            error: Some("Cursor did not close: pid 7".into()),
        };
        let value = serde_json::to_value(&last_stop).unwrap();
        assert_eq!(value["at"], 1_766_000_000_000_i64);
        assert_eq!(value["result"], "failed");
        assert_eq!(value["reason"], "run_observed");
        assert_eq!(value["error"], "Cursor did not close: pid 7");
    }
}
