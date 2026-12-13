//! Supervises the Agent Host daemon so BYOK stays the only inference egress.

mod bypass;
mod endpoint;
mod placeholder;
mod shutdown;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use parking_lot::RwLock;
use serde::Serialize;
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, DropGuard};

use self::bypass::BypassPlan;

/// Discovery is cheap and runs every second; the full stop/lock pass is
/// throttled so a busy daemon is not asked to shut down on every tick.
const DISCOVERY_INTERVAL: Duration = Duration::from_secs(1);
const STARTUP_FULL_RECONCILE_WINDOW: Duration = Duration::from_secs(60);
const FULL_RECONCILE_INTERVAL: Duration = Duration::from_secs(15);
const BUSY_RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// Long enough for a cancelled reconcile to release its own placeholders and
/// root locks after the daemon-stop timeout is cancelled cooperatively.
const SUPERVISOR_STOP_WAIT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentHostState {
    Disabled,
    Applying,
    Active,
    WaitingBusy,
    Monitoring,
    Degraded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuardMode {
    Enforce,
    Monitor,
}

impl GuardMode {
    fn from_enabled(enabled: bool) -> Self {
        if enabled {
            Self::Enforce
        } else {
            Self::Monitor
        }
    }

    fn plan(self) -> &'static str {
        match self {
            Self::Enforce => "in_process_only",
            Self::Monitor => "allow_daemon",
        }
    }

    fn initial_state(self) -> AgentHostState {
        match self {
            Self::Enforce => AgentHostState::Applying,
            Self::Monitor => AgentHostState::Monitoring,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct AgentHostStatus {
    pub state: AgentHostState,
    pub plan: &'static str,
    pub endpoints: Vec<String>,
    pub roots: Vec<String>,
    pub missing_roots: Vec<String>,
    pub last_error: Option<String>,
}

pub(crate) struct AgentHostSupervisor {
    cancel: DropGuard,
    task: JoinHandle<Vec<String>>,
    status: Arc<RwLock<AgentHostStatus>>,
}

impl AgentHostSupervisor {
    pub(crate) fn start(guard_enabled: bool, release_error: Option<String>) -> Self {
        let cancel = CancellationToken::new();
        let mode = GuardMode::from_enabled(guard_enabled);
        let state = match (mode, release_error.is_some()) {
            (GuardMode::Monitor, true) => AgentHostState::Degraded,
            _ => mode.initial_state(),
        };
        let status = Arc::new(RwLock::new(AgentHostStatus {
            state,
            plan: mode.plan(),
            endpoints: Vec::new(),
            roots: Vec::new(),
            missing_roots: Vec::new(),
            last_error: release_error.clone(),
        }));
        let task = tokio::spawn(run(cancel.clone(), status.clone(), mode, release_error));
        Self {
            cancel: cancel.drop_guard(),
            task,
            status,
        }
    }

    pub(crate) async fn stop(self) -> Vec<String> {
        let Self {
            cancel,
            mut task,
            status,
        } = self;
        drop(cancel);
        let mut errors = Vec::new();
        match tokio::time::timeout(SUPERVISOR_STOP_WAIT, &mut task).await {
            Ok(Ok(release_errors)) => errors.extend(release_errors),
            Ok(Err(error)) => errors.push(format!(
                "the Agent Host supervisor stopped abnormally: {error}"
            )),
            Err(_) => {
                task.abort();
                errors.push("the Agent Host supervisor did not stop in time".into());
            }
        }
        status.write().state = AgentHostState::Disabled;
        errors
    }

    pub(crate) fn status(&self) -> AgentHostStatus {
        self.status.read().clone()
    }
}

fn full_reconcile_due(
    changed: bool,
    startup: bool,
    now: Instant,
    next_full_at: Instant,
    busy_until: Instant,
) -> bool {
    (changed || startup || now >= next_full_at) && now >= busy_until
}

fn state_for(outcome: &bypass::BypassOutcome) -> AgentHostState {
    if outcome.missing_roots > 0 || outcome.error.is_some() {
        AgentHostState::Degraded
    } else if outcome.busy {
        AgentHostState::WaitingBusy
    } else if outcome.active {
        AgentHostState::Active
    } else {
        AgentHostState::Degraded
    }
}

fn publish(status: &RwLock<AgentHostStatus>, plan: &BypassPlan, state: Option<AgentHostState>) {
    let mut status = status.write();
    status.endpoints = plan
        .endpoints()
        .iter()
        .map(endpoint::Endpoint::display)
        .collect();
    if let Some(state) = state {
        status.roots = plan
            .roots()
            .iter()
            .map(|root| root.display().to_string())
            .collect();
        status.missing_roots = plan
            .missing_roots()
            .iter()
            .map(|root| root.display().to_string())
            .collect();
        status.last_error = plan.last_error().map(str::to_owned);
        status.state = state;
    }
}

async fn run(
    cancel: CancellationToken,
    status: Arc<RwLock<AgentHostStatus>>,
    mode: GuardMode,
    release_error: Option<String>,
) -> Vec<String> {
    let mut plan = BypassPlan::new();
    if let Some(error) = release_error {
        plan.record_release_error(error);
    }
    let started_at = Instant::now();
    let mut next_full_at = started_at;
    let mut busy_until = started_at;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let changed = plan.discover().await;
        if cancel.is_cancelled() {
            break;
        }
        match mode {
            GuardMode::Enforce => {
                let now = Instant::now();
                let startup = now.duration_since(started_at) < STARTUP_FULL_RECONCILE_WINDOW;
                let due = full_reconcile_due(changed, startup, now, next_full_at, busy_until);
                if due {
                    status.write().state = AgentHostState::Applying;
                    let outcome = match plan.reconcile(&cancel).await {
                        Some(outcome) => outcome,
                        None => break,
                    };
                    let finished = Instant::now();
                    if outcome.busy {
                        busy_until = finished + BUSY_RETRY_INTERVAL;
                        next_full_at = busy_until;
                    } else {
                        next_full_at = finished + FULL_RECONCILE_INTERVAL;
                    }
                    publish(&status, &plan, Some(state_for(&outcome)));
                } else {
                    publish(&status, &plan, None);
                }
            }
            GuardMode::Monitor => {
                let state = if plan.release_failed() {
                    AgentHostState::Degraded
                } else {
                    AgentHostState::Monitoring
                };
                publish(&status, &plan, Some(state));
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(DISCOVERY_INTERVAL) => {}
            _ = cancel.cancelled() => break,
        }
    }
    let errors = plan.stop().await;
    status.write().state = AgentHostState::Disabled;
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(
        busy: bool,
        active: bool,
        error: Option<&str>,
        missing_roots: usize,
    ) -> bypass::BypassOutcome {
        bypass::BypassOutcome {
            busy,
            active,
            error: error.map(str::to_owned),
            missing_roots,
        }
    }

    #[test]
    fn a_missing_root_reports_degraded_even_while_the_daemon_is_busy() {
        assert_eq!(
            state_for(&outcome(true, false, None, 1)),
            AgentHostState::Degraded
        );
    }

    #[test]
    fn a_busy_daemon_without_lock_failures_waits() {
        assert_eq!(
            state_for(&outcome(true, false, None, 0)),
            AgentHostState::WaitingBusy
        );
    }

    #[test]
    fn a_held_root_reports_active() {
        assert_eq!(
            state_for(&outcome(false, true, None, 0)),
            AgentHostState::Active
        );
    }

    #[test]
    fn startup_forces_full_reconcile_every_discovery_tick() {
        let now = Instant::now();
        assert!(full_reconcile_due(
            false,
            true,
            now,
            now + FULL_RECONCILE_INTERVAL,
            now
        ));
    }

    #[test]
    fn a_busy_daemon_waits_five_seconds_before_the_next_full_reconcile() {
        let now = Instant::now();
        assert!(!full_reconcile_due(
            true,
            false,
            now,
            now,
            now + BUSY_RETRY_INTERVAL
        ));
        assert!(full_reconcile_due(
            true,
            false,
            now + BUSY_RETRY_INTERVAL,
            now,
            now + BUSY_RETRY_INTERVAL
        ));
    }

    #[test]
    fn steady_state_reconciles_every_fifteen_seconds() {
        let now = Instant::now();
        assert!(!full_reconcile_due(
            false,
            false,
            now,
            now + FULL_RECONCILE_INTERVAL,
            now
        ));
        assert!(full_reconcile_due(
            false,
            false,
            now + FULL_RECONCILE_INTERVAL,
            now + FULL_RECONCILE_INTERVAL,
            now
        ));
    }

    #[tokio::test]
    async fn a_monitoring_supervisor_starts_without_holding_the_daemon_root() {
        let supervisor = AgentHostSupervisor::start(false, None);
        let status = supervisor.status();
        assert_eq!(status.state, AgentHostState::Monitoring);
        assert_eq!(status.plan, "allow_daemon");
        assert!(status.roots.is_empty());
        assert!(status.missing_roots.is_empty());
        assert!(status.last_error.is_none());
        let _ = supervisor.stop().await;
    }

    #[tokio::test]
    async fn a_monitoring_supervisor_reports_a_release_failure() {
        let supervisor = AgentHostSupervisor::start(false, Some("root: rollback failed".into()));
        let status = supervisor.status();
        assert_eq!(status.state, AgentHostState::Degraded);
        assert_eq!(status.plan, "allow_daemon");
        assert_eq!(status.last_error.as_deref(), Some("root: rollback failed"));
        assert!(status.roots.is_empty());
        let _ = supervisor.stop().await;
    }

    #[test]
    fn monitoring_serializes_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&AgentHostState::Monitoring).unwrap(),
            "\"monitoring\""
        );
    }
}
