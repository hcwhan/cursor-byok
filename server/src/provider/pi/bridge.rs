//! Routes authenticated loopback tool requests to their owning Pi session.
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, net::SocketAddr, sync::Arc};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolBridgeReply {
    pub content: Vec<Value>,
    pub is_error: bool,
}
pub(crate) struct PendingToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    pub reply: oneshot::Sender<ToolBridgeReply>,
}
pub(crate) struct BridgeEndpoint {
    pub url: String,
    pub token: String,
    pub calls: mpsc::UnboundedReceiver<PendingToolCall>,
}
#[derive(Clone)]
pub(crate) struct PiBridgeServer(Arc<Inner>);
struct Inner {
    addr: SocketAddr,
    token: String,
    sessions: Mutex<HashMap<Uuid, mpsc::UnboundedSender<PendingToolCall>>>,
    stop: CancellationToken,
}
pub(crate) struct BridgeGuard {
    server: PiBridgeServer,
    id: Uuid,
}
impl Drop for BridgeGuard {
    fn drop(&mut self) {
        self.server.0.sessions.lock().remove(&self.id);
    }
}
impl PiBridgeServer {
    pub(crate) async fn start() -> crate::Result<Self> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let stop = CancellationToken::new();
        let server = Self(Arc::new(Inner {
            addr: listener.local_addr()?,
            token: format!(
                "{}{}",
                Uuid::new_v4().simple(),
                &Uuid::new_v4().simple().to_string()[..16]
            ),
            sessions: Mutex::new(HashMap::new()),
            stop: stop.clone(),
        }));
        let app = Router::new()
            .route("/sessions/{id}/tool-call", post(call))
            .with_state(server.clone());
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app)
                .with_graceful_shutdown(stop.cancelled_owned())
                .await
            {
                tracing::error!(%e,"Pi bridge stopped");
            }
        });
        Ok(server)
    }
    pub(crate) fn register_session(&self) -> (BridgeEndpoint, BridgeGuard) {
        let id = Uuid::new_v4();
        let (tx, calls) = mpsc::unbounded_channel();
        self.0.sessions.lock().insert(id, tx);
        (
            BridgeEndpoint {
                url: format!("http://{}/sessions/{id}/tool-call", self.0.addr),
                token: self.0.token.clone(),
                calls,
            },
            BridgeGuard {
                server: self.clone(),
                id,
            },
        )
    }
    pub(crate) fn shutdown(&self) {
        self.0.stop.cancel();
        self.0.sessions.lock().clear();
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolRequest {
    tool_call_id: String,
    name: String,
    arguments: Value,
}
async fn call(
    State(server): State<PiBridgeServer>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<ToolRequest>,
) -> Result<Json<ToolBridgeReply>, StatusCode> {
    if headers
        .get("authorization")
        .and_then(|s| s.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        != Some(server.0.token.as_str())
    {
        return Err(StatusCode::NOT_FOUND);
    }
    let id = Uuid::parse_str(&id).map_err(|_| StatusCode::NOT_FOUND)?;
    let (reply, rx) = oneshot::channel();
    server
        .0
        .sessions
        .lock()
        .get(&id)
        .ok_or(StatusCode::NOT_FOUND)?
        .send(PendingToolCall {
            id: req.tool_call_id,
            name: req.name,
            arguments: req.arguments,
            reply,
        })
        .map_err(|_| StatusCode::GONE)?;
    tokio::select! {v=rx=>v.map(Json).map_err(|_|StatusCode::GONE),()=server.0.stop.cancelled()=>Err(StatusCode::GONE)}
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn extension_reports_http_errors_without_enqueuing_an_unauthorized_tool() {
        let server = PiBridgeServer::start().await.unwrap();
        let (mut endpoint, _guard) = server.register_session();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bridge.mjs"), include_bytes!("bridge.mjs")).unwrap();
        let tools = dir.path().join("tools.json");
        std::fs::write(
            &tools,
            r#"[{"name":"original.name","parameters":{"type":"string","properties":null}}]"#,
        )
        .unwrap();
        let out = tokio::process::Command::new("node")
            .current_dir(dir.path())
            .env("BYOK_PI_TOOLS_FILE", tools)
            .env("BYOK_PI_BRIDGE_TOKEN", "wrong")
            .env("BYOK_PI_BRIDGE_URL", endpoint.url)
            .args([
                "--input-type=module",
                "-e",
                r#"
                import register from './bridge.mjs'; import assert from 'node:assert/strict';
                let tool;register({registerTool:t=>tool=t});
                assert.equal(tool.name,'original.name');
                assert.deepEqual(tool.parameters,{type:'object',properties:{}});
                const result=await tool.execute('raw-id',{});
                assert.equal(result.isError,true);assert.match(result.content[0].text,/HTTP 404/);
            "#,
            ])
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(matches!(
            endpoint.calls.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        server.shutdown();
    }
}
