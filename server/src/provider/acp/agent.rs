//! Managed `agy acp` agent sessions: one live process per Cursor conversation,
//! run in the user's real workspace with the agent's own tools and prompts.
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use futures_util::{future::BoxFuture, FutureExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, Mutex};
use tokio_util::sync::CancellationToken;

use crate::{store::Store, Error, Result};

use super::{
    binary,
    connection::{AcpConnection, PermissionPolicy},
    provider::set_option,
};

/// Live agent processes per app run; agy and the model behind it do the heavy
/// lifting, so a small cap keeps memory bounded while recent chats stay warm.
const MAX_LIVE_SESSIONS: usize = 4;
/// Session bindings persisted across restarts (`session/resume`); older rows
/// beyond this are dropped, so a dead session id never has to be retried.
const MAX_STORED_SESSIONS: usize = 200;
/// A session that cannot answer its setup calls inside this window is dead.
const SESSION_SETUP_TIMEOUT: Duration = Duration::from_secs(30);

/// How an agent process comes to life: binary override, working directory and
/// the isolated gemini home. Tests inject duplex-pipe agents.
#[derive(Clone, Debug)]
pub(crate) struct AgentSpawn {
    pub binary: Option<PathBuf>,
    pub cwd: PathBuf,
    pub gemini_dir: PathBuf,
}

type AgentSpawner =
    Arc<dyn Fn(AgentSpawn) -> BoxFuture<'static, Result<AcpConnection>> + Send + Sync>;

/// One conversation's bound agent session, held for a turn's duration. While
/// a guard is out, the manager marks the slot busy; dropping it frees the
/// session for the next turn.
#[derive(Clone)]
pub(crate) struct AgentSession {
    inner: Arc<ActiveAgentSession>,
}

struct SessionOptionsState {
    model_id: String,
    effort: Option<String>,
    mode: &'static str,
    config_options: Option<Value>,
}

struct ActiveAgentSession {
    connection: AcpConnection,
    agy_session_id: String,
    cwd: PathBuf,
    binary_request: Option<String>,
    options: parking_lot::Mutex<SessionOptionsState>,
    busy: AtomicBool,
    last_used: parking_lot::Mutex<Instant>,
}

/// A slot is `None` while its bind is still in flight; a competing lease for
/// the same conversation replaces it and the orphan spawn dies on arrival.
struct SessionSlot {
    generation: u64,
    session: Option<Arc<ActiveAgentSession>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct StoredAgentSession {
    pub conversation_id: String,
    pub session_id: String,
    pub cwd: String,
    #[serde(default)]
    pub touched_ms: i64,
    #[serde(default)]
    pub synced_checkpoint_id: Option<i64>,
    #[serde(default)]
    pub last_native_checkpoint_id: Option<i64>,
}

/// One `session/update` notification (or the plan/usage variants) as the
/// conversation layer consumes it.
#[derive(Clone, Debug)]
pub(crate) enum AgentEvent {
    ThinkingDelta(String),
    TextDelta(String),
    /// A `tool_call`/`tool_call_update` merged so far; `status` is terminal on
    /// the last one (`completed`/`failed`/`cancelled`). Boxed: 232 bytes vs 24
    /// for the deltas keeps the event channel small.
    ToolCall(Box<AgentToolCall>),
    /// agy's `plan` update, as todo items.
    Plan(Vec<AgentTodo>),
    /// agy's `usage_update` context reading (tokens used of the window).
    ContextUsage {
        used: u64,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct AgentToolCall {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub title: String,
    pub status: String,
    pub raw_input: Value,
    pub raw_output: Option<Value>,
    pub content: Vec<Value>,
    pub locations: Vec<String>,
}

impl AgentToolCall {
    pub(crate) fn terminal(&self) -> bool {
        matches!(self.status.as_str(), "completed" | "failed" | "cancelled")
    }

    /// What the call returned: its text content, else its raw output's text —
    /// the same preference order the desktop chat applies.
    pub(crate) fn output(&self) -> String {
        for block in &self.content {
            if block.get("type").and_then(Value::as_str) != Some("content") {
                continue;
            }
            if let Some(text) = block
                .get("content")
                .and_then(|content| content.get("text"))
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                return text.to_owned();
            }
        }
        match &self.raw_output {
            Some(value) => ["output", "result", "text", "message"]
                .iter()
                .find_map(|key| {
                    value
                        .get(*key)
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned)
                })
                .or_else(|| value.as_str().map(str::to_owned))
                .unwrap_or_default(),
            None => String::new(),
        }
    }

    /// The file an edit reports in its diff content block: `(path, old, new)`.
    pub(crate) fn diff(&self) -> Option<(String, Option<String>, String)> {
        for block in &self.content {
            if block.get("type").and_then(Value::as_str) != Some("diff") {
                continue;
            }
            let path = block.get("path").and_then(Value::as_str)?;
            let new_text = block.get("newText").and_then(Value::as_str)?;
            let old_text = block
                .get("oldText")
                .and_then(Value::as_str)
                .map(str::to_owned);
            return Some((normalize_acp_path(path), old_text, new_text.to_owned()));
        }
        None
    }

    /// The file the call is about: its input path fields, else its location.
    pub(crate) fn path(&self) -> Option<String> {
        for key in [
            "Path",
            "AbsolutePath",
            "File",
            "TargetFile",
            "path",
            "file_path",
        ] {
            if let Some(path) = self
                .raw_input
                .get(key)
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty())
            {
                return Some(normalize_acp_path(path));
            }
        }
        self.locations.first().map(|path| normalize_acp_path(path))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct AgentTodo {
    pub content: String,
    pub status: String,
}

/// Strips a URL-style leading `/` before a Windows drive letter (`/E:/x`).
fn normalize_acp_path(path: &str) -> String {
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && matches!(bytes.get(3), Some(b'/') | Some(b'\\') | None)
    {
        return path[1..].to_owned();
    }
    path.to_owned()
}

/// What a run needs from the manager to bind its conversation's session.
pub(crate) struct AgentSessionRequest {
    pub conversation_id: String,
    /// The workspace the agent runs in; other workspace roots it may also read.
    pub cwd: PathBuf,
    pub additional_dirs: Vec<PathBuf>,
    pub model_id: String,
    pub effort: Option<String>,
    /// agy's mode id: `"plan"`, `"auto"` or `"default"`.
    pub mode: &'static str,
    /// The catalog's custom binary path, when one is configured.
    pub binary_request: Option<String>,
    /// `mcpServers` handed to `session/new`/`session/resume`; empty means none.
    pub mcp_servers: Vec<Value>,
}

/// Keeps one `agy acp` agent per Cursor conversation: bound sessions persist
/// in `service_settings` so a restart resumes the agent's own history, and the
/// live set is capped with LRU eviction.
#[derive(Clone)]
pub struct AcpAgentManager {
    inner: Arc<ManagerInner>,
}

struct ManagerInner {
    store: Store,
    spawner: AgentSpawner,
    gemini_dir: PathBuf,
    sessions: Mutex<HashMap<String, SessionSlot>>,
    /// The conversation→agent-session bindings, loaded on first use.
    persisted: Mutex<Option<HashMap<String, StoredAgentSession>>>,
    next_generation: AtomicU64,
}

impl AcpAgentManager {
    pub fn managed(store: Store, app_version: &str) -> Result<Self> {
        let gemini_dir = crate::config::managed_data_dir()?.join("acp-agent-gemini");
        std::fs::create_dir_all(&gemini_dir)?;
        let version = app_version.to_owned();
        Ok(Self::with_spawner(
            store,
            gemini_dir,
            Arc::new(move |spawn| {
                let version = version.clone();
                async move {
                    let binary =
                        binary::locate(spawn.binary.as_deref().and_then(|path| path.to_str()))?;
                    AcpConnection::spawn(
                        &binary,
                        &spawn.cwd,
                        Some(&spawn.gemini_dir),
                        &version,
                        PermissionPolicy::AutoApprove,
                    )
                }
                .boxed()
            }),
        ))
    }

    pub(crate) fn with_spawner(store: Store, gemini_dir: PathBuf, spawner: AgentSpawner) -> Self {
        Self {
            inner: Arc::new(ManagerInner {
                store,
                spawner,
                gemini_dir,
                sessions: Mutex::new(HashMap::new()),
                persisted: Mutex::new(None),
                next_generation: AtomicU64::new(0),
            }),
        }
    }

    /// Binds the conversation to a live agent session: an idle one matching
    /// the workspace and binary is reused, a bound-but-dead one is resumed
    /// through `session/resume`, and anything else starts `session/new`.
    /// The returned session is exclusive until the guard is dropped.
    pub(crate) async fn lease(&self, request: AgentSessionRequest) -> Result<AgentSession> {
        let generation = self.inner.next_generation.fetch_add(1, Ordering::Relaxed);
        {
            let mut sessions = self.inner.sessions.lock().await;
            let reusable = sessions
                .get(&request.conversation_id)
                .and_then(|slot| slot.session.as_ref())
                .filter(|session| {
                    !session.busy.load(Ordering::Acquire)
                        && session.connection.is_alive()
                        && session.cwd == request.cwd
                        && session.binary_request == request.binary_request
                })
                .cloned();
            if let Some(session) = reusable {
                session.busy.store(true, Ordering::Release);
                *session.last_used.lock() = Instant::now();
                drop(sessions);
                let guard = AgentSession { inner: session };
                sync_session_options(&guard.inner, &request).await?;
                return Ok(guard);
            }
            // Mid-turn leftovers, dead processes and moved workspaces are all
            // evicted the same way; a superseding run's fresh session is the
            // correct continuation.
            if let Some(slot) = sessions.remove(&request.conversation_id) {
                if let Some(stale) = slot.session {
                    tokio::spawn(async move { stale.connection.kill().await });
                }
            }
            // Reserve the slot so a second lease for this conversation cannot
            // race the spawn below; the generation identifies the winner.
            sessions.insert(
                request.conversation_id.clone(),
                SessionSlot {
                    generation,
                    session: None,
                },
            );
        }
        match self.bind(&request).await {
            Ok(session) => {
                let session = Arc::new(session);
                {
                    let mut sessions = self.inner.sessions.lock().await;
                    match sessions.get_mut(&request.conversation_id) {
                        Some(slot) if slot.generation == generation => {
                            slot.session = Some(session.clone());
                        }
                        _ => {
                            drop(sessions);
                            // A competing lease won while we spawned; this
                            // orphan must die here or it leaks past the cap.
                            session.connection.kill().await;
                            return Err(Error::Provider(
                                "Antigravity session was replaced while starting".into(),
                            ));
                        }
                    }
                }
                self.record(&request, &session.agy_session_id).await;
                Ok(AgentSession { inner: session })
            }
            Err(error) => {
                let mut sessions = self.inner.sessions.lock().await;
                if sessions
                    .get(&request.conversation_id)
                    .is_some_and(|slot| slot.generation == generation)
                {
                    sessions.remove(&request.conversation_id);
                }
                Err(error)
            }
        }
    }

    /// Spawns the process and opens (resuming when possible) the agy session.
    async fn bind(&self, request: &AgentSessionRequest) -> Result<ActiveAgentSession> {
        // Evict before spawning so the cap counts the incoming process.
        self.evict_lru().await;
        let connection = tokio::time::timeout(
            SESSION_SETUP_TIMEOUT,
            (self.inner.spawner)(AgentSpawn {
                binary: request.binary_request.clone().map(PathBuf::from),
                cwd: request.cwd.clone(),
                gemini_dir: self.inner.gemini_dir.clone(),
            }),
        )
        .await
        .map_err(|_| Error::Provider("agy acp did not start within 30 seconds".into()))??;
        tokio::time::timeout(SESSION_SETUP_TIMEOUT, connection.ensure_initialized())
            .await
            .map_err(|_| {
                Error::Provider("agy acp did not initialize within 30 seconds".into())
            })??;

        let cwd = request.cwd.to_string_lossy().into_owned();
        let stored = self.stored(&request.conversation_id).await;
        let base = json!({
            "cwd": cwd,
            "mcpServers": request.mcp_servers,
            "additionalDirectories": request
                .additional_dirs
                .iter()
                .map(|dir| dir.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
        });
        let mut session_info = None;
        if let Some(stored) = stored.filter(|stored| stored.cwd == cwd) {
            let mut resume = base.clone();
            resume["sessionId"] = json!(stored.session_id);
            match tokio::time::timeout(
                SESSION_SETUP_TIMEOUT,
                connection.request("session/resume", resume),
            )
            .await
            {
                Ok(Ok(info)) => session_info = Some(info),
                Ok(Err(error)) => {
                    // A gone session (deleted, another account) falls back to a
                    // fresh one; a dead process cannot continue at all.
                    if !connection.is_alive() {
                        return Err(error);
                    }
                    tracing::info!(
                        session_id = %stored.session_id,
                        %error,
                        "agy session/resume failed; starting a new session"
                    );
                }
                Err(_) => {
                    if !connection.is_alive() {
                        return Err(Error::Provider("agy stopped during session/resume".into()));
                    }
                    tracing::warn!("agy session/resume timed out; starting a new session");
                }
            }
        }
        let session_info = match session_info {
            Some(info) => info,
            None => {
                // The managed agent runs with its own system prompt: appending
                // engine/tool-banning text here would poison its prompt cache
                // and disable the tools this mode exists for.
                tokio::time::timeout(
                    SESSION_SETUP_TIMEOUT,
                    connection.request("session/new", base),
                )
                .await
                .map_err(|_| Error::Provider("agy session/new timed out".into()))??
            }
        };
        let agy_session_id = session_info
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Provider("agy session/new returned no sessionId".into()))?
            .to_owned();

        let initial_options = session_info.get("configOptions").cloned();
        let active = ActiveAgentSession {
            connection,
            agy_session_id,
            cwd: request.cwd.clone(),
            binary_request: request.binary_request.clone(),
            options: parking_lot::Mutex::new(SessionOptionsState {
                model_id: String::new(),
                effort: None,
                mode: "",
                config_options: initial_options,
            }),
            busy: AtomicBool::new(true),
            last_used: parking_lot::Mutex::new(Instant::now()),
        };
        sync_session_options(&active, request).await?;
        Ok(active)
    }

    /// Directory backing the agent's isolated `--gemini-dir` home.
    pub(crate) fn gemini_dir(&self) -> &std::path::Path {
        &self.inner.gemini_dir
    }

    /// Last Cursor checkpoint this conversation's `agy` session has already seen.
    pub(crate) async fn synced_checkpoint(&self, conversation_id: &str) -> Option<i64> {
        self.stored(conversation_id)
            .await
            .and_then(|stored| stored.synced_checkpoint_id)
    }

    /// Last Cursor checkpoint written by this conversation's native ACP agent.
    pub(crate) async fn last_native_checkpoint(&self, conversation_id: &str) -> Option<i64> {
        self.stored(conversation_id)
            .await
            .and_then(|stored| stored.last_native_checkpoint_id)
    }

    /// Records the settled checkpoint after a completed native ACP turn so
    /// subsequent BYOK→ACP and ACP→BYOK transitions know the exact boundary.
    pub(crate) async fn mark_synced(&self, conversation_id: &str, checkpoint_id: i64) {
        // Ensure the persisted cache is loaded before mutating.
        let _ = self.stored(conversation_id).await;
        let mut persisted = self.inner.persisted.lock().await;
        let Some(sessions) = persisted.as_mut() else {
            return;
        };
        if let Some(entry) = sessions.get_mut(conversation_id) {
            entry.synced_checkpoint_id = Some(checkpoint_id);
            entry.last_native_checkpoint_id = Some(checkpoint_id);
            entry.touched_ms = now_ms();
            if let Err(error) = self.inner.store.save_acp_agent_sessions(sessions).await {
                tracing::warn!(%error, "cannot persist ACP synced checkpoint");
            }
        }
    }

    async fn stored(&self, conversation_id: &str) -> Option<StoredAgentSession> {
        let mut persisted = self.inner.persisted.lock().await;
        if persisted.is_none() {
            match self.inner.store.acp_agent_sessions().await {
                Ok(sessions) => *persisted = Some(sessions),
                Err(error) => {
                    tracing::warn!(%error, "cannot read stored ACP agent sessions");
                    *persisted = Some(HashMap::new());
                }
            }
        }
        persisted
            .as_ref()
            .and_then(|sessions| sessions.get(conversation_id).cloned())
    }

    /// Persists the new binding, evicting the oldest rows past the cap.
    async fn record(&self, request: &AgentSessionRequest, agy_session_id: &str) {
        let mut persisted = self.inner.persisted.lock().await;
        let Some(sessions) = persisted.as_mut() else {
            return;
        };
        let previous = sessions.get(&request.conversation_id).cloned();
        let resumed_same = previous
            .as_ref()
            .is_some_and(|prev| prev.session_id == agy_session_id);
        sessions.insert(
            request.conversation_id.clone(),
            StoredAgentSession {
                conversation_id: request.conversation_id.clone(),
                session_id: agy_session_id.to_owned(),
                cwd: request.cwd.to_string_lossy().into_owned(),
                touched_ms: now_ms(),
                synced_checkpoint_id: if resumed_same {
                    previous.as_ref().and_then(|prev| prev.synced_checkpoint_id)
                } else {
                    None
                },
                last_native_checkpoint_id: previous
                    .as_ref()
                    .and_then(|prev| prev.last_native_checkpoint_id),
            },
        );
        if sessions.len() > MAX_STORED_SESSIONS {
            let mut ordered = sessions.values().cloned().collect::<Vec<_>>();
            ordered.sort_by_key(|session| session.touched_ms);
            for evicted in ordered
                .into_iter()
                .take(sessions.len() - MAX_STORED_SESSIONS)
            {
                sessions.remove(&evicted.conversation_id);
            }
        }
        if let Err(error) = self.inner.store.save_acp_agent_sessions(sessions).await {
            tracing::warn!(%error, "cannot persist ACP agent sessions");
        }
    }

    /// Kills the least recently used idle sessions until a new one fits the cap.
    async fn evict_lru(&self) {
        let victims = {
            let mut sessions = self.inner.sessions.lock().await;
            if sessions.len() < MAX_LIVE_SESSIONS {
                return;
            }
            let mut by_use = sessions
                .iter()
                .filter_map(|(id, slot)| {
                    let session = slot.session.as_ref()?;
                    if session.busy.load(Ordering::Acquire) {
                        return None;
                    }
                    Some((id.clone(), *session.last_used.lock()))
                })
                .collect::<Vec<_>>();
            by_use.sort_by_key(|(_, used)| *used);
            by_use
                .into_iter()
                .take(sessions.len().saturating_sub(MAX_LIVE_SESSIONS - 1))
                .filter_map(|(id, _)| sessions.remove(&id))
                .collect::<Vec<_>>()
        };
        for victim in victims {
            if let Some(session) = victim.session {
                session.connection.kill().await;
            }
        }
    }

    /// Aborts the conversation's turn and drops its session: a cancelled agy
    /// turn leaves the session mid-prompt, so the next run starts a new one.
    pub(crate) async fn cancel(&self, conversation_id: &str) {
        let slot = self.inner.sessions.lock().await.remove(conversation_id);
        if let Some(session) = slot.and_then(|slot| slot.session) {
            let _ = session
                .connection
                .notify(
                    "session/cancel",
                    json!({"sessionId": session.agy_session_id}),
                )
                .await;
            session.connection.kill().await;
        }
    }

    /// Ends every managed agent process.
    pub async fn shutdown(&self) {
        let sessions = std::mem::take(&mut *self.inner.sessions.lock().await);
        for slot in sessions.into_values() {
            if let Some(session) = slot.session {
                session.connection.kill().await;
            }
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Applies model, thought_level and mode onto a live session whenever they
/// differ from what was last set (both right after bind and on reused turns).
async fn sync_session_options(
    session: &ActiveAgentSession,
    request: &AgentSessionRequest,
) -> Result<()> {
    let (prev_model, prev_effort, prev_mode, mut options) = {
        let state = session.options.lock();
        (
            state.model_id.clone(),
            state.effort.clone(),
            state.mode,
            state.config_options.clone(),
        )
    };
    let model_changed = prev_model != request.model_id;
    let effort_changed = model_changed || prev_effort != request.effort;
    let mode_changed = prev_mode != request.mode;

    if model_changed {
        match tokio::time::timeout(
            SESSION_SETUP_TIMEOUT,
            set_option(
                &session.connection,
                &session.agy_session_id,
                "model",
                &request.model_id,
            ),
        )
        .await
        {
            Ok(Ok(fresh)) => {
                options = fresh.or(options);
                let mut state = session.options.lock();
                state.model_id = request.model_id.clone();
                state.config_options = options.clone();
            }
            Ok(Err(error)) if !session.connection.is_alive() => return Err(error),
            Ok(Err(error)) => {
                tracing::warn!(model = %request.model_id, %error, "agy model option not applied");
            }
            Err(_) => {
                return Err(Error::Provider(
                    "agy set_config_option model timed out".into(),
                ));
            }
        }
    }
    if effort_changed {
        if let Some(effort) = &request.effort {
            if super::provider::options_support(options.as_ref(), "thought_level", effort) {
                match tokio::time::timeout(
                    SESSION_SETUP_TIMEOUT,
                    set_option(
                        &session.connection,
                        &session.agy_session_id,
                        "thought_level",
                        effort,
                    ),
                )
                .await
                {
                    Ok(Ok(fresh)) => {
                        if let Some(fresh) = fresh {
                            options = Some(fresh);
                        }
                        let mut state = session.options.lock();
                        state.effort = Some(effort.clone());
                        state.config_options = options.clone();
                    }
                    Ok(Err(error)) if !session.connection.is_alive() => return Err(error),
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "agy thought_level option not applied");
                    }
                    Err(_) => {
                        return Err(Error::Provider(
                            "agy set_config_option thought_level timed out".into(),
                        ));
                    }
                }
            }
        } else {
            session.options.lock().effort = None;
        }
    }
    if mode_changed {
        match tokio::time::timeout(
            SESSION_SETUP_TIMEOUT,
            session.connection.request(
                "session/set_mode",
                json!({"sessionId": session.agy_session_id, "modeId": request.mode}),
            ),
        )
        .await
        {
            Ok(Ok(_)) => {
                session.options.lock().mode = request.mode;
            }
            Ok(Err(error)) if !session.connection.is_alive() => return Err(error),
            Ok(Err(error)) => {
                tracing::warn!(mode = request.mode, %error, "agy session/set_mode not applied");
            }
            Err(_) => {
                tracing::warn!(mode = request.mode, "agy session/set_mode timed out");
            }
        }
    }
    Ok(())
}

impl AgentSession {
    pub(crate) fn session_id(&self) -> &str {
        &self.inner.agy_session_id
    }

    /// The process is still up: a dead session gets evicted so the next turn
    /// spawns fresh instead of resuming a corpse.
    pub(crate) fn is_alive(&self) -> bool {
        self.inner.connection.is_alive()
    }

    /// Sends `session/prompt` and streams this session's updates as
    /// `AgentEvent`s until the prompt resolves. On cancellation the caller
    /// runs [`AcpAgentManager::cancel`], which owns `session/cancel` and the
    /// session's removal.
    pub(crate) async fn run_turn(
        &self,
        prompt: Vec<Value>,
        cancellation: &CancellationToken,
        events: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<Value> {
        let mut notifications = self.inner.connection.notifications();
        let prompting = self.inner.connection.request(
            "session/prompt",
            json!({"sessionId": self.inner.agy_session_id, "prompt": prompt}),
        );
        let mut prompting = std::pin::pin!(prompting);
        let mut calls = HashMap::<String, AgentToolCall>::new();
        let result = loop {
            tokio::select! {
                () = cancellation.cancelled() => break Err(Error::Cancelled),
                reason = self.inner.connection.closed() => {
                    break Err(Error::Provider(format!("agy stopped mid-turn: {reason}")));
                }
                result = &mut prompting => break result,
                notification = notifications.recv() => {
                    match notification {
                        Ok(notification) => {
                            let mut dropped = false;
                            for event in session_update(
                                &notification,
                                &self.inner.agy_session_id,
                                &mut calls,
                            ) {
                                if events.send(event).is_err() {
                                    dropped = true;
                                    break;
                                }
                            }
                            if dropped {
                                break Err(Error::Cancelled);
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(missed)) => {
                            tracing::warn!(missed, "agy agent updates dropped by slow reader");
                        }
                        Err(broadcast::error::RecvError::Closed) => {}
                    }
                }
            }
        };
        // Queued updates between the last recv and the result still belong to
        // this turn; agy can resolve session/prompt before the reader drains.
        while let Ok(notification) = notifications.try_recv() {
            for event in session_update(&notification, &self.inner.agy_session_id, &mut calls) {
                let _ = events.send(event);
            }
        }
        result
    }
}

impl Drop for AgentSession {
    /// Frees the session for the next turn. The flag lives on the session
    /// itself, so marking an evicted one is harmless — a fresh slot never
    /// shares it. The process stays alive: agy's own transcript lives on.
    fn drop(&mut self) {
        self.inner.busy.store(false, Ordering::Release);
        *self.inner.last_used.lock() = Instant::now();
    }
}

/// Merges one `session/update` notification into tool-call state and yields
/// the events it represents.
fn session_update(
    notification: &Value,
    session_id: &str,
    calls: &mut HashMap<String, AgentToolCall>,
) -> Vec<AgentEvent> {
    if notification.get("method").and_then(Value::as_str) != Some("session/update") {
        return Vec::new();
    }
    let params = notification.get("params").unwrap_or(&Value::Null);
    if params.get("sessionId").and_then(Value::as_str) != Some(session_id) {
        return Vec::new();
    }
    let update = params.get("update").unwrap_or(&Value::Null);
    match update.get("sessionUpdate").and_then(Value::as_str) {
        Some("agent_message_chunk") => text_of(update.get("content"))
            .map(|text| vec![AgentEvent::TextDelta(text)])
            .unwrap_or_default(),
        Some("agent_thought_chunk") => text_of(update.get("content"))
            .map(|text| vec![AgentEvent::ThinkingDelta(text)])
            .unwrap_or_default(),
        Some("tool_call") | Some("tool_call_update") => {
            let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
                return Vec::new();
            };
            let call = calls.entry(id.to_owned()).or_insert_with(|| AgentToolCall {
                id: id.to_owned(),
                name: String::new(),
                kind: String::new(),
                title: String::new(),
                status: String::new(),
                raw_input: Value::Null,
                raw_output: None,
                content: Vec::new(),
                locations: Vec::new(),
            });
            merge_tool_call(call, update);
            vec![AgentEvent::ToolCall(Box::new(call.clone()))]
        }
        Some("plan") => {
            let entries = update
                .get("entries")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            vec![AgentEvent::Plan(
                entries
                    .iter()
                    .filter_map(|entry| {
                        Some(AgentTodo {
                            content: entry.get("content").and_then(Value::as_str)?.to_owned(),
                            status: entry
                                .get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("pending")
                                .to_owned(),
                        })
                    })
                    .collect(),
            )]
        }
        Some("usage_update") => {
            let used = update.get("used").and_then(Value::as_u64).unwrap_or(0);
            let size = update.get("size").and_then(Value::as_u64).unwrap_or(0);
            if used == 0 && size == 0 {
                Vec::new()
            } else {
                vec![AgentEvent::ContextUsage { used }]
            }
        }
        _ => Vec::new(),
    }
}

fn merge_tool_call(call: &mut AgentToolCall, update: &Value) {
    if let Some(name) = update.get("name").and_then(Value::as_str) {
        call.name = name.to_owned();
    }
    if let Some(kind) = update.get("kind").and_then(Value::as_str) {
        call.kind = kind.to_owned();
    }
    if let Some(title) = update.get("title").and_then(Value::as_str) {
        call.title = title.to_owned();
    }
    if let Some(status) = update.get("status").and_then(Value::as_str) {
        call.status = status.to_owned();
    }
    if let Some(input) = update
        .get("rawInput")
        .or_else(|| update.get("args"))
        .filter(|input| input.is_object())
    {
        call.raw_input = input.clone();
    }
    if update.get("rawOutput").is_some() {
        call.raw_output = update.get("rawOutput").cloned();
    }
    if let Some(content) = update.get("content").and_then(Value::as_array) {
        call.content = content.clone();
    }
    if let Some(locations) = update.get("locations").and_then(Value::as_array) {
        call.locations = locations
            .iter()
            .filter_map(|location| {
                location
                    .get("path")
                    .and_then(Value::as_str)
                    .map(normalize_acp_path)
            })
            .collect();
    }
}

fn text_of(content: Option<&Value>) -> Option<String> {
    content
        .and_then(|content| content.get("text"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}
