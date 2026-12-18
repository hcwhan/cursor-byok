//! What a phone can see of, and do with, the conversations in Cursor's Agents Window.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use futures_util::{stream::FuturesUnordered, StreamExt};
use prost::Message;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::watch;
use uuid::Uuid;

use crate::{
    cursor::{
        conversation::UpstreamRetries,
        protocol::proto::agent::v1::{
            self as pb, agent_host_turn_awaiting_input::Question, interaction_query::Query,
            interaction_response::Result as Reply,
            respond_to_agent_host_interaction_request::Answer, watch_agent_host_sessions_event,
        },
        transport::MessageModes,
    },
    Error, Result,
};

use super::{
    relay::Relay,
    ssh::{Kept, SshChat, SshChats},
    ssh_host::{Clients, Events, SshHost},
    transcript::file_name,
};

const WORKSPACES_INTERVAL: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_secs(2);
/// Older turns stay on the computer: a phone has no use for megabytes of them.
const HISTORY_TURNS: usize = 40;
/// Cursor refuses to be asked for more at once.
const MAX_BLOBS: usize = 64;

#[derive(Clone, PartialEq, Message)]
struct SshSessionFilter {
    #[prost(string, repeated, tag = "4")]
    workspace_paths: Vec<String>,
    #[prost(bool, tag = "5")]
    match_any_workspace_root: bool,
}

#[derive(Clone)]
pub(super) struct Sessions {
    relay: Relay,
    modes: MessageModes,
    ssh: SshChats,
    retries: UpstreamRetries,
    ssh_routes: Arc<parking_lot::RwLock<BTreeMap<String, SshHost>>>,
    ssh_config: Option<std::path::PathBuf>,
    ssh_clients: Arc<Clients>,
    /// Approval kinds the phone said "always" to, by session.
    always: Arc<std::sync::Mutex<BTreeMap<String, std::collections::HashSet<&'static str>>>>,
}

/// What the agent was asked for is answered with one of these.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Verdict {
    Approve,
    Reject,
    /// Approve, and approve what asks the same way in this session from now on.
    Always,
    Answers(Vec<QuestionAnswer>),
}

#[derive(Debug, Deserialize)]
pub(super) struct QuestionAnswer {
    question: String,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    text: String,
}

/// The desktop and each forwarded host publish independently.
#[derive(Clone, Default, PartialEq)]
pub(super) struct Overview {
    desktop: Option<Desktop>,
    hosts: BTreeMap<SshHost, BTreeMap<String, pb::AgentHostSession>>,
}

#[derive(Clone, Default, PartialEq)]
struct Desktop {
    workspaces: Vec<String>,
    sessions: BTreeMap<String, pb::AgentHostSession>,
    /// Cursor keeps these from remote control; they can only be read.
    ssh: Vec<SshChat>,
}

/// A workspace as the phone lists it.
#[derive(Default)]
struct Listed<'a> {
    path: &'a str,
    host: Option<&'a str>,
    can_create: bool,
    /// With when each was last changed.
    chats: Vec<(i64, Value)>,
}

impl Overview {
    pub fn has_workspace(&self, path: &str) -> bool {
        self.desktop
            .as_ref()
            .is_some_and(|desktop| desktop.workspaces.iter().any(|known| known == path))
            || self.hosts.keys().any(|host| {
                host.workspaces
                    .iter()
                    .any(|folder| ssh_workspace(&host.host, folder) == path)
            })
    }

    /// The open workspaces of this computer, for what may be read through it:
    /// the workspaces Cursor lists, and the ones its sessions sit in, which
    /// the list only catches up with seconds later.
    pub fn workspaces(&self) -> Vec<String> {
        let Some(desktop) = &self.desktop else {
            return Vec::new();
        };
        let mut workspaces = desktop.workspaces.clone();
        for session in desktop.sessions.values() {
            if let Some(path) = workspace_path(session.workspace.as_ref()) {
                if !workspaces.iter().any(|known| known == path) {
                    workspaces.push(path.to_owned());
                }
            }
        }
        workspaces
    }

    pub fn is_ssh(&self, session: &str) -> bool {
        self.desktop
            .as_ref()
            .is_some_and(|desktop| desktop.ssh.iter().any(|chat| chat.id == session))
            && self.ssh_session(session).is_none()
    }

    fn ssh_session(&self, id: &str) -> Option<&pb::AgentHostSession> {
        self.hosts.values().find_map(|sessions| sessions.get(id))
    }

    pub fn model(&self, session: &str) -> Option<pb::RequestedModel> {
        let session = self
            .desktop
            .as_ref()
            .and_then(|desktop| desktop.sessions.get(session))
            .or_else(|| self.ssh_session(session))?;
        match &session.requested_model {
            Some(model) => Some(pb::RequestedModel {
                model_id: model.model_id.clone(),
                max_mode: model.max_mode,
                parameters: model.parameters.clone(),
                ..Default::default()
            }),
            None => session.model_id.clone().map(|model_id| pb::RequestedModel {
                model_id,
                ..Default::default()
            }),
        }
    }

    /// Workspaces with their conversations, the most recent first.
    pub fn view(&self) -> Value {
        if self.desktop.is_none() && self.hosts.is_empty() {
            return json!({"reachable": false, "workspaces": []});
        }
        let mut listed: BTreeMap<String, Listed> = BTreeMap::new();
        let desktop = self.desktop.as_ref();
        for path in desktop.into_iter().flat_map(|desktop| &desktop.workspaces) {
            let workspace = listed.entry(path.clone()).or_default();
            workspace.path = path;
            workspace.can_create = true;
        }
        // A subagent's session is part of the conversation that started it.
        for session in desktop
            .into_iter()
            .flat_map(|desktop| desktop.sessions.values())
            .filter(|it| it.parent.is_none())
        {
            let Some(path) = workspace_path(session.workspace.as_ref()) else {
                continue;
            };
            let workspace = listed.entry(path.into()).or_default();
            workspace.path = path;
            workspace.can_create = true;
            workspace.chats.push((
                updated_ms(session),
                json!({
                    "id": session.session_id,
                    "label": session.title.clone().unwrap_or_default(),
                    "state": state(session),
                    "updatedAt": updated_ms(session),
                }),
            ));
        }
        for (host, sessions) in &self.hosts {
            for path in &host.workspaces {
                let workspace = listed.entry(ssh_workspace(&host.host, path)).or_default();
                workspace.path = path;
                workspace.host = Some(&host.host);
                workspace.can_create = true;
            }
            for session in sessions.values().filter(|session| session.parent.is_none()) {
                let Some(path) = workspace_path(session.workspace.as_ref()) else {
                    continue;
                };
                let Some(workspace) = listed.get_mut(&ssh_workspace(&host.host, path)) else {
                    continue;
                };
                workspace.chats.push((updated_ms(session), json!({"id": session.session_id, "label": session.title.clone().unwrap_or_default(), "state": state(session), "updatedAt": updated_ms(session)})));
            }
        }
        for chat in desktop.into_iter().flat_map(|desktop| &desktop.ssh) {
            if self.ssh_session(&chat.id).is_some() {
                continue;
            }
            let workspace = listed.entry(chat.workspace()).or_default();
            workspace.path = &chat.path;
            workspace.host = Some(&chat.host);
            workspace.chats.push((
                chat.updated_ms,
                json!({
                    "id": chat.id,
                    "label": chat.title,
                    "state": if chat.running { "running" } else { "idle" },
                    "updatedAt": chat.updated_ms,
                    "readOnly": true,
                }),
            ));
        }
        let mut listed = listed.into_iter().collect::<Vec<_>>();
        for (_, workspace) in &mut listed {
            workspace
                .chats
                .sort_by_key(|(updated, _)| std::cmp::Reverse(*updated));
        }
        listed.sort_by_key(|(_, workspace)| {
            std::cmp::Reverse(workspace.chats.first().map(|(updated, _)| *updated))
        });
        json!({
            "reachable": true,
            "workspaces": listed.into_iter().map(|(id, workspace)| json!({
                "id": id,
                "title": file_name(workspace.path),
                "host": workspace.host,
                "canCreate": workspace.can_create,
                "chats": workspace.chats.into_iter().map(|(_, chat)| chat).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        })
    }
}

/// Cursor leaves out a session's title and time when they did not change, as it
/// does once the session is opened; without them it would list as untitled and
/// as old as 1970. The rest is taken as sent: a missing running turn means none.
fn keep(sessions: &mut BTreeMap<String, pb::AgentHostSession>, mut session: pb::AgentHostSession) {
    if let Some(known) = sessions.get(&session.session_id) {
        session.title = session.title.or_else(|| known.title.clone());
        session.updated_at = session.updated_at.or(known.updated_at);
    }
    sessions.insert(session.session_id.clone(), session);
}

fn ssh_workspace(host: &str, path: &str) -> String {
    format!("ssh://{host}{path}")
}

fn workspace_path(workspace: Option<&pb::AgentHostWorkspace>) -> Option<&str> {
    workspace?.workspace_paths.first().map(String::as_str)
}

fn updated_ms(session: &pb::AgentHostSession) -> i64 {
    session
        .updated_at
        .as_ref()
        .map(|time| time.seconds * 1_000 + i64::from(time.nanos) / 1_000_000)
        .unwrap_or(0)
}

fn state(session: &pb::AgentHostSession) -> &'static str {
    match session.status() {
        pb::AgentHostSessionStatus::Running => "running",
        pb::AgentHostSessionStatus::AwaitingInput => "waiting",
        _ => "idle",
    }
}

impl Sessions {
    pub fn new(relay: Relay, modes: MessageModes, ssh: SshChats, retries: UpstreamRetries) -> Self {
        Self {
            relay,
            modes,
            ssh,
            retries,
            ssh_routes: Default::default(),
            ssh_config: None,
            ssh_clients: Default::default(),
            always: Default::default(),
        }
    }

    pub fn with_ssh_config(mut self, path: std::path::PathBuf) -> Self {
        self.ssh_config = Some(path);
        self
    }

    async fn configured_ssh_hosts(&self) -> Vec<SshHost> {
        let Some(path) = &self.ssh_config else {
            return Vec::new();
        };
        match tokio::fs::read(path).await {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(hosts) => hosts,
                Err(error) => {
                    tracing::warn!(%error, "invalid SSH Agent Host configuration");
                    Vec::new()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                tracing::warn!(%error, "cannot read SSH Agent Host configuration");
                Vec::new()
            }
        }
    }

    async fn follow_ssh(&self, report: &watch::Sender<Overview>) {
        let mut refresh = tokio::time::interval(WORKSPACES_INTERVAL);
        let mut configured = BTreeSet::new();
        let mut in_flight = BTreeSet::new();
        let mut probes = FuturesUnordered::new();
        let mut reported_invalid: BTreeMap<SshHost, String> = BTreeMap::new();
        let mut reported_probe_failures: BTreeMap<SshHost, String> = BTreeMap::new();
        loop {
            tokio::select! {
                _ = refresh.tick() => {
                    let hosts = self.configured_ssh_hosts().await;
                    let mut invalid = BTreeMap::new();
                    for host in &hosts {
                        if let Err(error) = host.endpoint() {
                            invalid.insert(host.clone(), error.to_string());
                        }
                    }
                    for (host, error) in &invalid {
                        if reported_invalid.get(host) != Some(error) {
                            tracing::warn!(
                                host = %host.host,
                                socket = %host.socket.display(),
                                %error,
                                "ignoring SSH Agent Host with an invalid endpoint"
                            );
                        }
                    }
                    reported_invalid = invalid;
                    configured = hosts.into_iter().filter(|host| {
                        !host.host.is_empty()
                            && !host.workspaces.is_empty()
                            && host.endpoint().is_ok()
                            && host.workspaces.iter().all(|path| path.starts_with('/'))
                    }).collect();
                    reported_probe_failures.retain(|host, _| configured.contains(host));
                    self.ssh_clients.retain(&configured);
                    report.send_if_modified(|overview| {
                        let before = overview.hosts.len();
                        overview.hosts.retain(|host, _| configured.contains(host));
                        overview.hosts.len() != before
                    });
                    for host in &configured {
                        if in_flight.insert(host.clone()) {
                            probes.push(self.probe_ssh(host.clone()));
                        }
                    }
                }
                Some((host, sessions)) = probes.next(), if !probes.is_empty() => {
                    in_flight.remove(&host);
                    if !configured.contains(&host) {
                        continue;
                    }
                    match sessions {
                        Ok(sessions) => {
                            reported_probe_failures.remove(&host);
                            // Keep offline sessions bound to their last SSH host, never to the desktop.
                            self.ssh_routes.write().extend(
                                sessions.keys().map(|id| (id.clone(), host.clone())),
                            );
                            report.send_if_modified(|overview| {
                                if overview.hosts.get(&host) == Some(&sessions) {
                                    return false;
                                }
                                overview.hosts.insert(host, sessions);
                                true
                            });
                        }
                        Err(error) => {
                            let message = error.to_string();
                            if reported_probe_failures.get(&host).map(String::as_str)
                                != Some(message.as_str())
                            {
                                tracing::warn!(
                                    host = %host.host,
                                    socket = %host.socket.display(),
                                    error = %message,
                                    "SSH Agent Host probe failed"
                                );
                            }
                            reported_probe_failures.insert(host.clone(), message);
                            report
                                .send_if_modified(|overview| overview.hosts.remove(&host).is_some());
                        }
                    }
                }
            }
        }
    }

    async fn probe_ssh(
        &self,
        host: SshHost,
    ) -> (SshHost, Result<BTreeMap<String, pb::AgentHostSession>>) {
        let listed: Result<pb::ListAgentHostSessionsResponse> = self
            .ssh_clients
            .call(
                &host,
                "ListSessions",
                &SshSessionFilter {
                    workspace_paths: host.workspaces.clone(),
                    match_any_workspace_root: true,
                },
            )
            .await;
        let sessions = listed.map(|result| {
            result
                .sessions
                .into_iter()
                .filter(|session| {
                    session.workspace.as_ref().is_some_and(|workspace| {
                        !workspace.workspace_paths.is_empty()
                            && workspace
                                .workspace_paths
                                .iter()
                                .all(|path| host.workspaces.contains(path))
                    })
                })
                .map(|session| (session.session_id.clone(), session))
                .collect()
        });
        (host, sessions)
    }

    fn ssh_route(&self, session: &str) -> Option<SshHost> {
        self.ssh_routes.read().get(session).cloned()
    }

    async fn session_call<Q: Message, A: Message + Default>(
        &self,
        session: &str,
        method: &str,
        request: &Q,
    ) -> Result<A> {
        if let Some(host) = self.ssh_route(session) {
            if !self.configured_ssh_hosts().await.contains(&host) {
                return Err(Error::Config(
                    "SSH Agent Host is no longer configured".into(),
                ));
            }
            self.ssh_clients.call(&host, method, request).await
        } else {
            self.relay.call(method, request).await
        }
    }

    pub(super) fn always_allow(&self, session_id: &str, kind: &'static str) {
        self.always
            .lock()
            .expect("always-allow lock")
            .entry(session_id.into())
            .or_default()
            .insert(kind);
    }

    pub(super) fn is_always_allowed(&self, session_id: &str, kind: &'static str) -> bool {
        self.always
            .lock()
            .expect("always-allow lock")
            .get(session_id)
            .is_some_and(|kinds| kinds.contains(kind))
    }

    /// Which time its model is being tried again; `None` while it answers.
    pub fn retry(&self, session_id: &str) -> Option<u32> {
        self.retries.attempt(session_id)
    }

    /// An SSH conversation, unless nothing was added since `last`.
    pub async fn kept(&self, session_id: &str, last: Option<&Kept>) -> Result<Option<Kept>> {
        let last = last.map(|kept| (kept.checkpoint, kept.running));
        self.ssh.read(session_id, last).await
    }

    /// Keeps `report` at what Cursor says, across reconnections, until dropped.
    pub async fn follow(&self, report: &watch::Sender<Overview>) {
        tokio::select! {
            () = self.follow_desktop(report) => {}
            () = self.follow_ssh(report) => {}
        }
    }

    async fn follow_desktop(&self, report: &watch::Sender<Overview>) {
        let mut connected = self.relay.connected();
        loop {
            let connection = *connected.borrow_and_update();
            if connection.is_some() {
                tokio::select! {
                    result = self.watch_desktop(report) => {
                        if let Err(error) = result {
                            tracing::debug!(%error, "Cursor session watch ended");
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(RETRY) => {}
                            _ = connected.changed() => {}
                        }
                    },
                    _ = connected.changed() => {}
                }
            } else {
                report.send_if_modified(|overview| overview.desktop.take().is_some());
                if connected.changed().await.is_err() {
                    return;
                }
            }
        }
    }

    async fn watch_desktop(&self, report: &watch::Sender<Overview>) -> Result<()> {
        use watch_agent_host_sessions_event::Event;
        let request = pb::WatchAgentHostSessionsRequest {
            all_workspaces: Some(true),
        };
        let mut events = Box::pin(
            self.relay
                .stream::<_, pb::WatchAgentHostSessionsEvent>("WatchSessions", &request)?,
        );
        let mut refresh = tokio::time::interval(WORKSPACES_INTERVAL);
        let mut desktop = Desktop::default();
        loop {
            tokio::select! {
                event = events.next() => {
                    let Some(event) = event else { return Ok(()) };
                    match event?.event {
                        Some(Event::Snapshot(snapshot)) => {
                            desktop.sessions = snapshot
                                .sessions
                                .into_iter()
                                .map(|session| (session.session_id.clone(), session))
                                .collect();
                        }
                        Some(
                            Event::Added(pb::AgentHostSessionAdded { session })
                            | Event::Updated(pb::AgentHostSessionUpdated { session }),
                        ) => {
                            if let Some(session) = session {
                                keep(&mut desktop.sessions, session);
                            }
                        }
                        Some(Event::Deleted(deleted)) => {
                            desktop.sessions.remove(&deleted.session_id);
                        }
                        // A keepalive.
                        None => {}
                    }
                }
                _ = refresh.tick() => {
                    match self.workspaces().await {
                        Ok(workspaces) => desktop.workspaces = workspaces,
                        Err(error) => tracing::debug!(%error, "cannot list local Agent workspaces"),
                    }
                    match self.ssh.list().await {
                        Ok(chats) => desktop.ssh = chats,
                        // Those of this computer are still worth showing.
                        Err(error) => tracing::warn!(%error, "cannot list the SSH conversations"),
                    }
                }
            }
            report.send_if_modified(|last| {
                if last.desktop.as_ref() == Some(&desktop) {
                    return false;
                }
                last.desktop = Some(desktop.clone());
                true
            });
        }
    }

    async fn workspaces(&self) -> Result<Vec<String>> {
        let response: pb::ListAgentHostWorkspacesResponse = self
            .relay
            .call("ListWorkspaces", &pb::ListAgentHostWorkspacesRequest {})
            .await?;
        Ok(response
            .workspaces
            .iter()
            .filter_map(|workspace| workspace_path(Some(workspace)).map(str::to_owned))
            .collect())
    }

    pub async fn create(&self, overview: &Overview, workspace: &str) -> Result<String> {
        let target = overview.hosts.keys().find_map(|host| {
            host.workspaces
                .iter()
                .find(|path| ssh_workspace(&host.host, path) == workspace)
                .map(|path| (host, path))
        });
        if workspace.starts_with("ssh://") && target.is_none() {
            return Err(Error::Config(
                "SSH workspace is not connected or allowed".into(),
            ));
        }
        let session_id = Uuid::new_v4().to_string();
        let request = pb::CreateAgentHostSessionRequest {
            session_id: session_id.clone(),
            session_options: Some(pb::AgentHostSessionOptions {
                workspace_paths: vec![target.map_or(workspace, |(_, path)| path).into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        if let Some((host, _)) = target {
            if !self.configured_ssh_hosts().await.contains(host) {
                return Err(Error::Config(
                    "SSH Agent Host is no longer configured".into(),
                ));
            }
            self.ssh_clients
                .call::<_, pb::CreateAgentHostSessionResponse>(host, "CreateSession", &request)
                .await?;
            self.ssh_routes
                .write()
                .insert(session_id.clone(), host.clone());
        } else {
            self.relay
                .call::<_, pb::CreateAgentHostSessionResponse>("CreateSession", &request)
                .await?;
        }
        Ok(session_id)
    }

    pub fn attach(&self, session_id: &str) -> Result<(Events<pb::AgentHostSessionEvent>, bool)> {
        let request = pb::AttachAgentHostSessionRequest {
            session_id: session_id.into(),
            last_event_id: None,
        };
        match self.ssh_route(session_id) {
            Some(host) => {
                let this = self.clone();
                Ok((
                    Box::pin(async_stream::try_stream! {
                        if !this.configured_ssh_hosts().await.contains(&host) {
                            Err(Error::Config("SSH Agent Host is no longer configured".into()))?;
                        }
                        let mut stream = this.ssh_clients.stream(&host, "AttachSession", &request)?;
                        while let Some(event) = stream.next().await { yield event?; }
                    }),
                    true,
                ))
            }
            None => Ok((
                Box::pin(self.relay.stream("AttachSession", &request)?),
                false,
            )),
        }
    }

    /// The turns a saved state refers to, the latest ones only.
    pub async fn history(
        &self,
        session_id: &str,
        state: &pb::ConversationStateStructure,
    ) -> Result<Vec<pb::AgentConversationTurn>> {
        use pb::conversation_turn_structure::Turn;
        let first = state.turns.len().saturating_sub(HISTORY_TURNS);
        let ids = &state.turns[first..];
        let blobs = self.blobs(session_id, ids.to_vec()).await?;
        let mut structures = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(data) = blobs.get(id) else { continue };
            let turn = pb::ConversationTurnStructure::decode(data.as_slice())?.turn;
            if let Some(Turn::AgentConversationTurn(turn)) = turn {
                structures.push(turn);
            }
        }
        let parts = structures
            .iter()
            .flat_map(|turn| std::iter::once(&turn.user_message).chain(&turn.steps))
            .filter(|id| !id.is_empty())
            .cloned()
            .collect();
        let blobs = self.blobs(session_id, parts).await?;
        structures
            .into_iter()
            .map(|turn| {
                let user = blobs.get(&turn.user_message);
                let steps = turn.steps.iter().filter_map(|id| blobs.get(id));
                Ok(pb::AgentConversationTurn {
                    user_message: user
                        .map(|data| pb::UserMessage::decode(data.as_slice()))
                        .transpose()?,
                    steps: steps
                        .map(|data| Ok(pb::ConversationStep::decode(data.as_slice())?))
                        .collect::<Result<_>>()?,
                    request_id: turn.request_id,
                })
            })
            .collect()
    }

    async fn blobs(
        &self,
        session_id: &str,
        wanted: Vec<Vec<u8>>,
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        let mut found = BTreeMap::new();
        for wanted in wanted.chunks(MAX_BLOBS) {
            found.extend(self.few_blobs(session_id, wanted.to_vec()).await?);
        }
        Ok(found)
    }

    async fn few_blobs(
        &self,
        session_id: &str,
        mut wanted: Vec<Vec<u8>>,
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        let mut found = BTreeMap::new();
        while !wanted.is_empty() {
            let response: pb::GetAgentHostSessionBlobsResponse = self
                .session_call(
                    session_id,
                    "GetSessionBlobs",
                    &pb::GetAgentHostSessionBlobsRequest {
                        session_id: session_id.into(),
                        blob_ids: wanted,
                        max_response_bytes: None,
                    },
                )
                .await?;
            // Nothing new: what is left does not fit any answer.
            if response.blobs.is_empty() {
                break;
            }
            found.extend(response.blobs.into_iter().map(|it| (it.blob_id, it.data)));
            wanted = response.remaining_blob_ids;
        }
        Ok(found)
    }

    pub async fn send(
        &self,
        session_id: &str,
        text: String,
        mode: pb::AgentMode,
        model: pb::RequestedModel,
    ) -> Result<()> {
        let message_id = Uuid::new_v4().to_string();
        self.modes.choose(message_id.clone(), mode);
        if self.ssh_route(session_id).is_some() {
            let request = pb::SendAgentHostActionRequest {
                session_id: session_id.into(),
                action: Some(pb::ConversationAction {
                    action: Some(pb::conversation_action::Action::UserMessageAction(
                        pb::UserMessageAction {
                            user_message: Some(pb::UserMessage {
                                text,
                                message_id,
                                mode: mode.into(),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }),
                model_id: Some(model.model_id.clone()),
                requested_model: Some(model),
                ..Default::default()
            };
            return self
                .session_call::<_, pb::SendAgentHostActionResponse>(
                    session_id,
                    "SendAction",
                    &request,
                )
                .await
                .map(drop);
        }
        let request = pb::SendAgentHostMessageRequest {
            session_id: session_id.into(),
            text,
            model_id: Some(model.model_id.clone()),
            requested_model: Some(model),
            message_id: Some(message_id),
            ..Default::default()
        };
        self.session_call::<_, pb::SendAgentHostMessageResponse>(
            session_id,
            "SendMessage",
            &request,
        )
        .await
        .map(drop)
    }

    pub async fn stop(&self, session_id: &str, turn_id: &str) -> Result<()> {
        let request = pb::InterruptAgentHostTurnRequest {
            session_id: session_id.into(),
            turn_id: turn_id.into(),
            reason: None,
        };
        self.session_call::<_, pb::InterruptAgentHostTurnResponse>(
            session_id,
            "InterruptTurn",
            &request,
        )
        .await
        .map(drop)
    }

    /// Whether the answer counted: not when it was already given elsewhere.
    pub async fn respond(
        &self,
        session_id: &str,
        asked: &pb::AgentHostTurnAwaitingInput,
        verdict: Verdict,
    ) -> Result<bool> {
        let request = pb::RespondToAgentHostInteractionRequest {
            session_id: session_id.into(),
            interaction_id: asked.interaction_id.clone(),
            answer: Some(answer(asked, verdict)?),
        };
        let response: pb::RespondToAgentHostInteractionResponse = self
            .session_call(session_id, "RespondToInteraction", &request)
            .await?;
        Ok(response.status() == pb::AgentHostInteractionResponseStatus::Accepted)
    }
}

fn answer(asked: &pb::AgentHostTurnAwaitingInput, verdict: Verdict) -> Result<Answer> {
    const DECLINED: &str = "The user declined.";
    let approved = matches!(verdict, Verdict::Approve | Verdict::Always);
    let query = match &asked.question {
        Some(Question::ExecApproval(_)) if !matches!(verdict, Verdict::Answers(_)) => {
            return Ok(Answer::ExecApproval(pb::AgentHostApprovalResult {
                approved,
                reason: (!approved).then(|| DECLINED.into()),
                ..Default::default()
            }));
        }
        Some(Question::InteractionQuery(query)) => query,
        _ => return Err(unanswerable()),
    };
    /// These answers differ only in their type.
    macro_rules! verdict {
        ($reply:ident, $module:ident) => {
            Reply::$reply(pb::$reply {
                result: Some(if approved {
                    pb::$module::Result::Approved(Default::default())
                } else {
                    pb::$module::Result::Rejected(pb::$module::Rejected {
                        reason: DECLINED.into(),
                    })
                }),
            })
        };
    }
    let result = match (&query.query, verdict) {
        (Some(Query::AskQuestionInteractionQuery(_)), verdict) => {
            use pb::ask_question_result::Result as Outcome;
            let result = match verdict {
                Verdict::Answers(answers) => Outcome::Success(pb::AskQuestionSuccess {
                    answers: answers
                        .into_iter()
                        .map(|answer| pb::ask_question_success::Answer {
                            question_id: answer.question,
                            selected_option_ids: answer.options,
                            freeform_text: answer.text,
                        })
                        .collect(),
                }),
                _ => Outcome::Rejected(pb::AskQuestionRejected {
                    reason: DECLINED.into(),
                }),
            };
            Reply::AskQuestionInteractionResponse(pb::AskQuestionInteractionResponse {
                result: Some(pb::AskQuestionResult {
                    result: Some(result),
                }),
            })
        }
        (_, Verdict::Answers(_)) => return Err(unanswerable()),
        (Some(Query::WebSearchRequestQuery(_)), _) => {
            verdict!(WebSearchRequestResponse, web_search_request_response)
        }
        (Some(Query::WebFetchRequestQuery(_)), _) => {
            verdict!(WebFetchRequestResponse, web_fetch_request_response)
        }
        (Some(Query::SwitchModeRequestQuery(_)), _) => {
            verdict!(SwitchModeRequestResponse, switch_mode_request_response)
        }
        (Some(Query::CreatePlanRequestQuery(_)), _) => {
            use pb::create_plan_result::Result as Outcome;
            Reply::CreatePlanRequestResponse(pb::CreatePlanRequestResponse {
                result: Some(pb::CreatePlanResult {
                    result: Some(if approved {
                        Outcome::Success(pb::CreatePlanSuccess {})
                    } else {
                        Outcome::Error(pb::CreatePlanError {
                            error: DECLINED.into(),
                        })
                    }),
                    ..Default::default()
                }),
            })
        }
        _ => return Err(unanswerable()),
    };
    Ok(Answer::InteractionResponse(pb::InteractionResponse {
        id: query.id,
        result: Some(result),
    }))
}

fn unanswerable() -> Error {
    Error::Protocol("this question can be answered only on the computer".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(
        title: Option<&str>,
        seconds: Option<i64>,
        running: Option<&str>,
    ) -> pb::AgentHostSession {
        pb::AgentHostSession {
            session_id: "s".into(),
            title: title.map(Into::into),
            updated_at: seconds.map(|seconds| prost_types::Timestamp { seconds, nanos: 0 }),
            running_turn_id: running.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn an_update_without_title_or_time_keeps_the_known_ones_and_takes_the_rest() {
        let mut sessions = BTreeMap::new();
        keep(
            &mut sessions,
            session(Some("General chat"), Some(100), Some("turn")),
        );
        keep(&mut sessions, session(None, None, None));
        let kept = &sessions["s"];
        assert_eq!(kept.title.as_deref(), Some("General chat"));
        assert_eq!(updated_ms(kept), 100_000);
        assert_eq!(
            kept.running_turn_id, None,
            "a turn that ended is not kept running"
        );

        keep(&mut sessions, session(Some("Renamed"), Some(200), None));
        assert_eq!(sessions["s"].title.as_deref(), Some("Renamed"));
        assert_eq!(updated_ms(&sessions["s"]), 200_000);
    }
}
