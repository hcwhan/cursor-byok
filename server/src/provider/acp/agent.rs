//! Managed `agy acp` agent sessions: one live process per Cursor conversation,
//! run in the user's real workspace with the agent's own tools and prompts.
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::{future::BoxFuture, FutureExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, Mutex, OwnedMutexGuard};

use crate::{
    model::{CanonicalMessage, CheckpointId, ConversationId},
    store::Store,
    Error, Result,
};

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

/// An exclusive transport lease. No prompt can be sent until its resume binding
/// has been durably consumed by `begin_turn`.
pub(crate) struct BoundSession {
    inner: Arc<ActiveAgentSession>,
    manager: AcpAgentManager,
    conversation_id: String,
    branch: CheckpointId,
    unseen: Vec<CanonicalMessage>,
    returning: bool,
    _turn: OwnedMutexGuard<()>,
}

/// A native turn whose process may already contain uncommitted input.
pub(crate) struct AgentSession {
    bound: BoundSession,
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
    last_used: parking_lot::Mutex<Instant>,
}

#[derive(Default)]
struct SessionSlot {
    // A superseding turn waits for the predecessor's cancellation or settlement.
    // In particular, its predecessor cannot clear or publish the new turn's binding.
    turn: Arc<Mutex<()>>,
    session: Option<Arc<ActiveAgentSession>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct StoredAgentSession {
    pub conversation_id: String,
    pub touched_ms: i64,
    pub last_native_checkpoint_id: Option<i64>,
    // Bindings written without the write-before-prompt protocol have no clean
    // cursor. Their last settled checkpoint is still useful for BYOK notices.
    clean: Option<CleanBinding>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CleanBinding {
    session_id: String,
    cwd: PathBuf,
    /// None only for a new transport that has never received a prompt.
    synced_checkpoint: Option<CheckpointId>,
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
    // Store persists the entire bounded map in one setting. Serialize its
    // read-modify-writes without holding the process registry across SQLite I/O.
    binding_writes: Mutex<()>,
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
                binding_writes: Mutex::new(()),
            }),
        }
    }

    /// Lease the conversation's current branch before the new turn appends its input.
    pub(crate) async fn lease(&self, request: AgentSessionRequest) -> Result<BoundSession> {
        let id = &request.conversation_id;
        let gate = self
            .inner
            .sessions
            .lock()
            .await
            .entry(id.clone())
            .or_default()
            .turn
            .clone();
        let turn = gate.lock_owned().await;
        let branch = self
            .inner
            .store
            .ensure_conversation(&ConversationId::new(id))
            .await?;
        let prior = self.inner.store.load_checkpoint_messages(branch).await?;
        let stored = self.inner.store.acp_agent_sessions().await?.remove(id);
        let mut clean = stored
            .and_then(|entry| entry.clean)
            .filter(|entry| entry.cwd == request.cwd);
        let mut seen = 0;
        if let Some(checkpoint) = clean.as_ref().and_then(|entry| entry.synced_checkpoint) {
            // Replacements start a different lineage, even if their text happens to match.
            let mut tip = Some(branch);
            while let Some(current) = tip {
                if current == checkpoint {
                    break;
                }
                tip = self.inner.store.checkpoint_parent(current).await?;
            }
            if tip == Some(checkpoint) {
                if checkpoint == branch {
                    seen = prior.len();
                } else {
                    let synced = self
                        .inner
                        .store
                        .load_checkpoint_messages(checkpoint)
                        .await?;
                    if let Some(suffix) = super::handoff::unseen_messages(&prior, &synced) {
                        seen = prior.len() - suffix.len();
                    } else {
                        clean = None;
                    }
                }
            } else {
                clean = None;
            }
        }
        let live = {
            let mut slots = self.inner.sessions.lock().await;
            let slot = slots.get_mut(id).ok_or(Error::Cancelled)?;
            slot.session.take()
        };
        let (inner, continued) = match live {
            Some(session)
                if clean
                    .as_ref()
                    .is_some_and(|binding| binding.session_id == session.agy_session_id)
                    && session.connection.is_alive()
                    && session.cwd == request.cwd
                    && session.binary_request == request.binary_request =>
            {
                sync_session_options(&session, &request).await?;
                (session, true)
            }
            stale => {
                if let Some(session) = stale {
                    session.connection.kill().await;
                }
                let (session, resumed) = self.bind(&request, clean.as_ref()).await?;
                (Arc::new(session), resumed)
            }
        };
        let through = continued
            .then(|| clean.as_ref().and_then(|entry| entry.synced_checkpoint))
            .flatten();
        let binding = CleanBinding {
            session_id: inner.agy_session_id.clone(),
            cwd: request.cwd,
            synced_checkpoint: through,
        };
        // A refused resume followed by session/new has seen nothing, even if
        // the peer returns the same opaque session id.
        if !continued
            || clean
                .as_ref()
                .is_none_or(|old| old.session_id != binding.session_id)
        {
            self.publish_binding(id, Some(binding), None).await?;
        }
        let mut slots = self.inner.sessions.lock().await;
        let slot = slots.get_mut(id).ok_or(Error::Cancelled)?;
        slot.session = Some(inner.clone());
        Ok(BoundSession {
            inner,
            manager: self.clone(),
            conversation_id: id.clone(),
            branch,
            unseen: prior
                .into_iter()
                .skip(if continued { seen } else { 0 })
                .collect(),
            returning: through.is_some(),
            _turn: turn,
        })
    }

    /// Spawns the process and opens (resuming when possible) the agy session.
    async fn bind(
        &self,
        request: &AgentSessionRequest,
        clean: Option<&CleanBinding>,
    ) -> Result<(ActiveAgentSession, bool)> {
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
        if let Some(stored) = clean {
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
        let resumed = session_info.is_some();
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
            last_used: parking_lot::Mutex::new(Instant::now()),
        };
        sync_session_options(&active, request).await?;
        Ok((active, resumed))
    }

    /// Directory backing the agent's isolated `--gemini-dir` home.
    pub(crate) fn gemini_dir(&self) -> &std::path::Path {
        &self.inner.gemini_dir
    }

    pub(crate) async fn last_native_checkpoint(&self, id: &str) -> Option<i64> {
        self.inner
            .store
            .acp_agent_sessions()
            .await
            .ok()?
            .get(id)?
            .last_native_checkpoint_id
    }

    async fn publish_binding(
        &self,
        id: &str,
        clean: Option<CleanBinding>,
        settled: Option<CheckpointId>,
    ) -> Result<()> {
        let _write = self.inner.binding_writes.lock().await;
        let mut sessions = self.inner.store.acp_agent_sessions().await?;
        let last_native_checkpoint_id = settled.map(|cp| cp.0).or_else(|| {
            sessions
                .get(id)
                .and_then(|entry| entry.last_native_checkpoint_id)
        });
        sessions.insert(
            id.to_owned(),
            StoredAgentSession {
                conversation_id: id.to_owned(),
                touched_ms: now_ms(),
                last_native_checkpoint_id,
                clean,
            },
        );
        if sessions.len() > MAX_STORED_SESSIONS {
            let mut oldest: Vec<_> = sessions
                .values()
                .filter(|entry| entry.conversation_id != id)
                .map(|entry| (entry.touched_ms, entry.conversation_id.clone()))
                .collect();
            oldest.sort();
            for (_, key) in oldest
                .into_iter()
                .take(sessions.len() - MAX_STORED_SESSIONS)
            {
                sessions.remove(&key);
            }
        }
        self.inner.store.save_acp_agent_sessions(&sessions).await
    }

    /// Kills the least recently used idle sessions until a new one fits the cap.
    async fn evict_lru(&self) {
        let victims = {
            let mut sessions = self.inner.sessions.lock().await;
            if sessions.len() <= MAX_LIVE_SESSIONS {
                return;
            }
            let mut by_use = sessions
                .iter()
                .filter_map(|(id, slot)| {
                    if Arc::strong_count(&slot.turn) != 1 {
                        return None;
                    }
                    Some((
                        id.clone(),
                        slot.session.as_ref().map(|s| *s.last_used.lock()),
                    ))
                })
                .collect::<Vec<_>>();
            by_use.sort_by_key(|(_, used)| *used);
            by_use
                .into_iter()
                .take(sessions.len().saturating_sub(MAX_LIVE_SESSIONS))
                .filter_map(|(id, _)| sessions.remove(&id))
                .collect::<Vec<_>>()
        };
        for victim in victims {
            if let Some(session) = victim.session {
                session.connection.kill().await;
            }
        }
    }

    /// A running prompt has already consumed its durable binding. Keep the
    /// slot's gate so a waiting replacement cannot race the cancellation.
    pub(super) async fn cancel(&self, conversation_id: &str) {
        let session = self
            .inner
            .sessions
            .lock()
            .await
            .get_mut(conversation_id)
            .and_then(|slot| slot.session.take());
        if let Some(session) = session {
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

impl BoundSession {
    pub(crate) fn session_id(&self) -> &str {
        &self.inner.agy_session_id
    }

    pub(crate) async fn begin_turn(self, base: CheckpointId) -> Result<AgentSession> {
        if self.branch != base {
            return Err(Error::Cancelled);
        }
        // A crash, failed checkpoint publication or abandoned future must not
        // leave any path to resume a transcript whose last prompt is unsettled.
        self.manager
            .publish_binding(&self.conversation_id, None, None)
            .await?;
        Ok(AgentSession { bound: self })
    }
}

impl AgentSession {
    pub(crate) fn session_id(&self) -> &str {
        self.bound.session_id()
    }
    pub(crate) fn handoff(&self) -> (&[CanonicalMessage], bool) {
        (&self.bound.unseen, self.bound.returning)
    }

    pub(crate) async fn cancel(&self) {
        self.bound.manager.cancel(&self.bound.conversation_id).await;
    }

    pub(crate) async fn mark_synced(&self, checkpoint: CheckpointId) -> Result<()> {
        self.bound
            .manager
            .publish_binding(
                &self.bound.conversation_id,
                Some(CleanBinding {
                    session_id: self.session_id().to_owned(),
                    cwd: self.bound.inner.cwd.clone(),
                    synced_checkpoint: Some(checkpoint),
                }),
                Some(checkpoint),
            )
            .await
    }

    /// Sends `session/prompt` and streams this session's updates as
    /// `AgentEvent`s until the prompt resolves. On cancellation the caller
    /// runs [`AcpAgentManager::cancel`], which owns `session/cancel` and the
    /// session's removal.
    pub(crate) async fn run_turn(
        &self,
        prompt: Vec<Value>,
        events: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<Value> {
        let mut notifications = self.bound.inner.connection.notifications();
        let prompting = self.bound.inner.connection.request(
            "session/prompt",
            json!({"sessionId": self.bound.inner.agy_session_id, "prompt": prompt}),
        );
        let mut prompting = std::pin::pin!(prompting);
        let mut calls = HashMap::<String, AgentToolCall>::new();
        let result = loop {
            tokio::select! {
                reason = self.bound.inner.connection.closed() => {
                    break Err(Error::Provider(format!("agy stopped mid-turn: {reason}")));
                }
                result = &mut prompting => break result,
                notification = notifications.recv() => {
                    match notification {
                        Ok(notification) => {
                            let mut dropped = false;
                            for event in session_update(
                                &notification,
                                &self.bound.inner.agy_session_id,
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
            for event in session_update(&notification, &self.bound.inner.agy_session_id, &mut calls)
            {
                let _ = events.send(event);
            }
        }
        result
    }
}

impl Drop for BoundSession {
    fn drop(&mut self) {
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

#[cfg(test)]
impl AcpAgentManager {
    /// Drives the real ACP connection without starting a process in the desktop workspace.
    pub(crate) fn with_test_peer(
        store: Store,
        dir: PathBuf,
        observe: impl Fn(&Value) + Send + Sync + 'static,
    ) -> Self {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let observe = Arc::new(observe);
        Self::with_spawner(
            store,
            dir,
            Arc::new(move |_| {
                let observe = observe.clone();
                async move {
                    let (client, peer) = tokio::io::duplex(64 * 1024);
                    let (rx, tx) = tokio::io::split(client);
                    let (read, mut write) = tokio::io::split(peer);
                    tokio::spawn(async move {
                        let mut lines = BufReader::new(read).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let message: Value = serde_json::from_str(&line).unwrap();
                            observe(&message);
                            let result = match message["method"].as_str().unwrap() {
                                "session/new" => {
                                    json!({"sessionId": uuid::Uuid::new_v4().to_string()})
                                }
                                "session/resume" => {
                                    json!({"sessionId": message["params"]["sessionId"]})
                                }
                                "session/prompt" => {
                                    match message["params"]["prompt"]
                                        .as_array()
                                        .unwrap()
                                        .last()
                                        .unwrap()["text"]
                                        .as_str()
                                    {
                                        Some("hold this prompt") => continue,
                                        Some("agent cancelled") => {
                                            json!({"stopReason":"cancelled"})
                                        }
                                        _ => json!({"stopReason":"end_turn"}),
                                    }
                                }
                                "session/cancel" => break,
                                _ => json!({}),
                            };
                            let reply =
                                json!({"jsonrpc":"2.0", "id": message["id"], "result":result});
                            if write
                                .write_all(format!("{reply}\n").as_bytes())
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    });
                    Ok(AcpConnection::for_test(
                        Box::new(tx),
                        rx,
                        PermissionPolicy::DenyAll,
                    ))
                }
                .boxed()
            }),
        )
    }
}
