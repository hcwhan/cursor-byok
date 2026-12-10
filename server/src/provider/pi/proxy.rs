//! Keeps Pi prompts alive across client tool rounds and reuses committed history prefixes.
use super::{
    bridge::{BridgeGuard, PendingToolCall, ToolBridgeReply},
    provider::PiPool,
    rpc::PiRpcConnection,
    types::PI_PROVIDER_ID,
};
use crate::{
    model::{
        ContentPart, ModelInvocation, ModelRequest, ProjectedContent, ProjectedMessage, Role,
        ToolDefinition, Usage,
    },
    provider::{CallRecorder, FinishReason, ModelEvent},
    Error, Result,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::Write,
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::{NamedTempFile, TempDir};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

type Output = mpsc::Sender<Result<ModelEvent>>;
const TTL: Duration = Duration::from_secs(3600);
#[derive(PartialEq)]
struct Spec {
    model: String,
    effort: Option<String>,
    instructions: String,
    tools: Vec<ToolDefinition>,
}
impl From<&ModelRequest> for Spec {
    fn from(r: &ModelRequest) -> Self {
        Self {
            model: r.model.model_id.clone(),
            effort: r.model.reasoning.effort.clone(),
            instructions: r.prompt.instructions.clone(),
            tools: r.prompt.tools.clone(),
        }
    }
}
struct Session {
    retired: Option<tokio::sync::oneshot::Sender<()>>,
    rpc: PiRpcConnection,
    _files: TempDir,
    _guard: BridgeGuard,
    calls: mpsc::UnboundedReceiver<PendingToolCall>,
    spec: Spec,
    conversation: String,
    history: Vec<ProjectedMessage>,
    pending: HashMap<String, PendingToolCall>,
}
#[derive(Default)]
struct State {
    idle: HashMap<Uuid, (Instant, Session)>,
    suspended: HashMap<Uuid, (Instant, Session)>,
    call_index: HashMap<String, Uuid>,
    generation: CancellationToken,
    closed: bool,
}
impl State {
    fn remove(&mut self, id: Uuid) -> Option<Session> {
        let (_, mut s) = self
            .suspended
            .remove(&id)
            .or_else(|| self.idle.remove(&id))?;
        s.retired.take();
        for k in s.pending.keys() {
            self.call_index.remove(k);
        }
        Some(s)
    }
}
#[derive(Default)]
pub(crate) struct PiSessions(Mutex<State>);
impl PiSessions {
    pub(super) fn reset(&self, closed: bool) {
        let mut state = self.0.lock();
        state.generation.cancel();
        *state = State {
            closed: state.closed || closed,
            ..Default::default()
        };
    }
    fn checkout(
        &self,
        spec: &Spec,
        i: &ModelInvocation,
    ) -> Result<(Option<Session>, CancellationToken)> {
        let mut st = self.0.lock();
        if st.closed {
            return Err(Error::Provider("Pi pool is shut down".into()));
        }
        let cid = &i.conversation_id;
        let external = cid.starts_with("external-api:");
        let resume = results(&i.request.history).find_map(|r| {
            let id = st.call_index.get(&r.call_id)?;
            let s = &st.suspended.get(id)?.1;
            (&s.spec == spec
                && (s.conversation == *cid
                    || external && s.conversation.starts_with("external-api:")))
            .then_some(*id)
        });
        let chosen = resume.or_else(|| {
            st.idle
                .iter()
                .filter(|(_, (_, s))| {
                    !s.rpc.is_closed()
                        && s.spec == *spec
                        && (s.conversation == *cid
                            || external && s.conversation.starts_with("external-api:"))
                        && prefix(&s.history, &i.request.history)
                })
                .max_by_key(|(_, (_, s))| s.history.len())
                .map(|(id, _)| *id)
        });
        let session = chosen.and_then(|id| st.remove(id));
        let stale: Vec<_> = st
            .suspended
            .iter()
            .filter(|(_, (_, s))| s.conversation == *cid)
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            st.remove(id);
        }
        Ok((session, st.generation.clone()))
    }
    fn park(
        self: &Arc<Self>,
        mut session: Session,
        generation: &CancellationToken,
        cancel: CancellationToken,
    ) {
        let id = Uuid::new_v4();
        let suspended = !session.pending.is_empty();
        let (retired, removed) = tokio::sync::oneshot::channel();
        session.retired = Some(retired);
        {
            let mut st = self.0.lock();
            if generation.is_cancelled() || st.closed {
                return;
            }
            if st.idle.len() + st.suspended.len() >= 8 {
                let oldest = *st
                    .idle
                    .iter()
                    .chain(&st.suspended)
                    .min_by_key(|(_, v)| v.0)
                    .unwrap()
                    .0;
                st.remove(oldest);
            }
            for key in session.pending.keys() {
                st.call_index.insert(key.clone(), id);
            }
            let table = if suspended {
                &mut st.suspended
            } else {
                &mut st.idle
            };
            table.insert(id, (Instant::now(), session));
        }
        let sessions = Arc::downgrade(self);
        let generation = generation.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = removed => return,
                () = generation.cancelled() => return,
                () = tokio::time::sleep(TTL) => {},
                () = cancel.cancelled(), if suspended => {},
            }
            let session = sessions.upgrade().and_then(|p| p.0.lock().remove(id));
            if let Some(mut s) = session {
                s.rpc.shutdown_and_kill().await;
            }
        });
    }
}
fn results(history: &[ProjectedMessage]) -> impl Iterator<Item = &crate::model::ToolResultContent> {
    history.iter().rev().map_while(|m| match &m.content {
        ProjectedContent::ToolResult(r) => Some(r),
        _ => None,
    })
}
fn prefix(old: &[ProjectedMessage], new: &[ProjectedMessage]) -> bool {
    !old.is_empty()
        && old.len() < new.len()
        && old.iter().zip(new).all(|(a, b)| {
            a.role == b.role
                && match (&a.content, &b.content) {
                    (
                        ProjectedContent::Assistant {
                            text: x, calls: i, ..
                        },
                        ProjectedContent::Assistant {
                            text: y, calls: j, ..
                        },
                    ) => x == y && i == j,
                    (x, y) => x == y,
                }
        })
        && new[old.len()..]
            .iter()
            .all(|m| matches!(m.content, ProjectedContent::Parts(_)) && m.role != Role::Assistant)
}
fn part(p: &ContentPart) -> Value {
    match p {
        ContentPart::Text { text } => json!({"type":"text","text":text}),
        ContentPart::Image { mime_type, data } => {
            json!({"type":"image","mimeType":mime_type,"data":STANDARD.encode(data)})
        }
    }
}
fn render(history: &[ProjectedMessage]) -> (String, Vec<Value>) {
    let mut text = Vec::new();
    let mut images = Vec::new();
    for (i, m) in history.iter().enumerate() {
        if history.len() > 1 {
            text.push(format!("[{:?}]", m.role));
        }
        match &m.content {
            ProjectedContent::Parts(ps) => {
                for p in ps {
                    match p {
                        ContentPart::Text { text: t } => text.push(t.clone()),
                        ContentPart::Image { .. } if i + 1 == history.len() => images.push(part(p)),
                        _ => text.push("[earlier image]".into()),
                    }
                }
            }
            ProjectedContent::Assistant { text: t, calls, .. } => {
                text.push(t.clone());
                for c in calls {
                    text.push(format!("[{} {}] {}", c.name, c.call_id, c.arguments));
                }
            }
            ProjectedContent::ToolResult(r) => {
                text.push(format!(
                    "[{} {} error={}] {}",
                    r.name, r.call_id, r.is_error, r.content
                ));
                for p in &r.provider_parts {
                    if let ContentPart::Text { text: t } = p {
                        text.push(t.clone());
                    }
                }
            }
        }
    }
    (text.join("\n"), images)
}
fn fresh(pool: &PiPool, spec: Spec, conversation: String) -> Result<Session> {
    let mut cmd = pool.command(None)?;
    let file = tempfile::tempdir_in(&pool.agent_dir)?;
    let extension = pool.agent_dir.join("byok-bridge.mjs");
    const BRIDGE: &str = include_str!("bridge.mjs");
    if std::fs::read(&extension).ok().as_deref() != Some(BRIDGE.as_bytes()) {
        let mut staged = NamedTempFile::new_in(&pool.agent_dir)?;
        staged.write_all(BRIDGE.as_bytes())?;
        staged.persist(&extension).map_err(|e| e.error)?;
    }
    let tools = file.path().join("tools.json");
    std::fs::write(&tools, serde_json::to_vec(&spec.tools)?)?;
    let prompt = file.path().join("system.txt");
    let mut instructions = spec.instructions.clone();
    if !spec.tools.is_empty() {
        instructions.push_str("\nUse the supplied Cursor tools with paths relative to the user's Workspace Path in <user_info>.");
    }
    std::fs::write(&prompt, instructions)?;
    let (endpoint, guard) = pool.bridge.register_session();
    cmd.args(["--provider", PI_PROVIDER_ID, "--model", &spec.model]);
    if let Some(level) = &spec.effort {
        cmd.args(["--thinking", level]);
    }
    cmd.arg("--system-prompt")
        .arg(prompt)
        .arg("--extension")
        .arg(extension)
        .env("BYOK_PI_TOOLS_FILE", tools)
        .env("BYOK_PI_BRIDGE_URL", endpoint.url)
        .env("BYOK_PI_BRIDGE_TOKEN", endpoint.token);
    Ok(Session {
        retired: None,
        rpc: pool.spawn(cmd)?,
        calls: endpoint.calls,
        _guard: guard,
        _files: file,
        spec,
        conversation,
        history: vec![],
        pending: Default::default(),
    })
}
async fn emit(out: &Output, e: ModelEvent) -> Result<()> {
    out.send(Ok(e)).await.map_err(|_| Error::Cancelled)
}
pub(super) async fn run_invocation(
    pool: Arc<PiPool>,
    i: ModelInvocation,
    rec: Option<CallRecorder>,
    cancel: CancellationToken,
    out: &Output,
) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let spec = Spec::from(&i.request);
    let (prior, generation) = pool.sessions.checkout(&spec, &i)?;
    let mut s = match prior {
        Some(s) => s,
        None => fresh(&pool, spec, i.conversation_id.clone())?,
    };
    s.conversation = i.conversation_id;
    let done = tokio::select! {
        biased;
        ()=cancel.cancelled()=>Err(Error::Cancelled),
        ()=generation.cancelled()=>Err(Error::Cancelled),
        ()=out.closed()=>Err(Error::Cancelled),
        result=turn(&mut s,i.request.history,i.call_id,rec,out)=>result,
    };
    match done {
        Ok(reason) => {
            pool.sessions.park(s, &generation, cancel);
            emit(out, ModelEvent::Done(reason)).await
        }
        Err(e) => {
            s.rpc.shutdown_and_kill().await;
            Err(e)
        }
    }
}
async fn turn(
    s: &mut Session,
    history: Vec<ProjectedMessage>,
    call_id: String,
    rec: Option<CallRecorder>,
    out: &Output,
) -> Result<FinishReason> {
    emit(
        out,
        ModelEvent::Start {
            model_call_id: call_id,
        },
    )
    .await?;
    if s.pending.is_empty() {
        let (message, images) = render(&history[s.history.len()..]);
        if let Some(r) = &rec {
            r.request(
                json!({"provider":"pi","model":s.spec.model}),
                &json!({"message":message,"images":images}),
            )
            .await?;
        }
        s.rpc.prompt(message, images).await?;
    } else {
        for r in results(&history) {
            if let Some(call) = s.pending.remove(&r.call_id) {
                let mut content = vec![];
                if !r.content.is_empty() {
                    content.push(json!({"type":"text","text":r.content}));
                }
                content.extend(r.provider_parts.iter().map(part));
                let _ = call.reply.send(ToolBridgeReply {
                    content,
                    is_error: r.is_error,
                });
            }
        }
        for (_, call) in s.pending.drain() {
            let _ = call.reply.send(ToolBridgeReply {
                content: vec![json!({"type":"text","text":"tool result was not provided"})],
                is_error: true,
            });
        }
    }
    s.history = history;
    let mut text = String::new();
    let mut thinking = String::new();
    let mut block = None;
    let mut batch = Vec::<PendingToolCall>::new();
    let mut expected = Vec::<String>::new();
    let mut deadline = None;
    let mut finish = None;
    loop {
        let event = tokio::select! {
            biased;
            event = s.rpc.event() => Some(event?),
            Some(call) = s.calls.recv() => {
                batch.push(call);
                deadline.get_or_insert_with(||tokio::time::Instant::now()+Duration::from_millis(60));
                None
            }
            () = async { match deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending().await,
            }} => break,
        };
        if let Some(v) = event {
            if let Some(r) = &rec {
                r.response_chunk(v.to_string().as_bytes()).await?;
            }
            match v["type"].as_str() {
                Some("message_update") => {
                    let e = &v["assistantMessageEvent"];
                    let is_thinking = match e["type"].as_str() {
                        Some("thinking_delta") => true,
                        Some("text_delta") => false,
                        _ => continue,
                    };
                    let delta = e["delta"].as_str().unwrap_or_default();
                    if block != Some(is_thinking) {
                        close(&mut block, out).await?;
                        emit(
                            out,
                            if is_thinking {
                                ModelEvent::ThinkingStart
                            } else {
                                ModelEvent::TextStart
                            },
                        )
                        .await?;
                        block = Some(is_thinking);
                    }
                    let event = if is_thinking {
                        thinking.push_str(delta);
                        ModelEvent::ThinkingDelta(delta.into())
                    } else {
                        text.push_str(delta);
                        ModelEvent::TextDelta(delta.into())
                    };
                    emit(out, event).await?;
                }
                Some("message_end") if v["message"]["role"] == "assistant" => {
                    let m = &v["message"];
                    close(&mut block, out).await?;
                    if let Some(u) = m.get("usage") {
                        emit(out, ModelEvent::Usage(usage(u))).await?;
                    }
                    match m["stopReason"].as_str() {
                        Some("error" | "aborted") => {
                            return Err(Error::Provider(
                                m["errorMessage"]
                                    .as_str()
                                    .unwrap_or("Pi prompt aborted")
                                    .into(),
                            ))
                        }
                        Some("toolUse") => {
                            expected = m["content"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter(|v| v["type"] == "toolCall")
                                .filter_map(|v| v["id"].as_str().map(str::to_owned))
                                .collect();
                        }
                        Some("length") => finish = Some(FinishReason::Length),
                        _ => finish = Some(FinishReason::Stop),
                    }
                }
                Some("agent_settled") => {
                    let reason = finish.ok_or_else(|| {
                        Error::Provider("Pi settled without an assistant reply".into())
                    })?;
                    s.history.push(ProjectedMessage {
                        message_id: Uuid::new_v4().to_string(),
                        role: Role::Assistant,
                        content: ProjectedContent::Assistant {
                            text,
                            thinking,
                            calls: vec![],
                            replay_state: None,
                        },
                    });
                    return Ok(reason);
                }
                _ => {}
            }
        }
        if !expected.is_empty()
            && expected
                .iter()
                .all(|id| batch.iter().any(|call| &call.id == id))
        {
            batch.sort_by_key(|c| expected.iter().position(|id| id == &c.id));
            break;
        }
    }
    close(&mut block, out).await?;
    for (index, call) in batch.into_iter().enumerate() {
        let call_id = format!("call_pi_{}", Uuid::new_v4().simple());
        emit(
            out,
            ModelEvent::ToolCallStart {
                index,
                call_id: call_id.clone(),
                name: call.name.clone(),
            },
        )
        .await?;
        emit(
            out,
            ModelEvent::ToolCallArgumentsDelta {
                index,
                delta: call.arguments.to_string(),
            },
        )
        .await?;
        emit(out, ModelEvent::ToolCallEnd { index }).await?;
        s.pending.insert(call_id, call);
    }
    Ok(FinishReason::ToolUse)
}
async fn close(block: &mut Option<bool>, out: &Output) -> Result<()> {
    if let Some(thinking) = block.take() {
        emit(
            out,
            if thinking {
                ModelEvent::ThinkingEnd
            } else {
                ModelEvent::TextEnd
            },
        )
        .await?;
    }
    Ok(())
}
fn usage(u: &Value) -> Usage {
    let input = u["input"].as_u64();
    let read = u["cacheRead"].as_u64();
    let write = u["cacheWrite"].as_u64();
    Usage {
        input_tokens: input,
        cache_read_tokens: read,
        cache_write_tokens: write,
        context_input_tokens: Some(
            input
                .unwrap_or(0)
                .saturating_add(read.unwrap_or(0))
                .saturating_add(write.unwrap_or(0)),
        ),
        output_tokens: u["output"].as_u64(),
        total_tokens: u["totalTokens"].as_u64(),
        ..Default::default()
    }
}
