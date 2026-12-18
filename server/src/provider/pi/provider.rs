//! Owns Pi launch configuration, model discovery and the BYOK provider stream.
use super::{
    bridge::PiBridgeServer,
    proxy::{self, PiSessions},
    rpc::PiRpcConnection,
    types::{default_ultra_models, PiModel, PI_PROVIDER_ID},
};
use crate::{
    model::ModelInvocation,
    provider::{CallRecorder, Provider, ProviderStream},
    Error, Result,
};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{process::Command, sync::mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

pub(crate) type PiSpawner = Arc<dyn Fn(Command) -> Result<PiRpcConnection> + Send + Sync>;
type Resolver = Arc<dyn Fn() -> Result<PathBuf> + Send + Sync>;
pub(crate) struct PiPool {
    pub(super) sessions: Arc<PiSessions>,
    pub(super) bridge: PiBridgeServer,
    pub(super) agent_dir: PathBuf,
    pub(super) sandbox_dir: PathBuf,
    binary: Resolver,
    spawner: PiSpawner,
}
impl PiPool {
    pub(crate) fn managed(
        data_dir: PathBuf,
        binary_resolver: Resolver,
        bridge: PiBridgeServer,
    ) -> Arc<Self> {
        Self::new(
            data_dir,
            binary_resolver,
            Arc::new(PiRpcConnection::spawn),
            bridge,
        )
    }
    #[cfg(all(test, unix))]
    pub(crate) fn with_spawner(
        data_dir: PathBuf,
        spawner: PiSpawner,
        bridge: PiBridgeServer,
    ) -> Arc<Self> {
        Self::new(data_dir, Arc::new(|| Ok("pi".into())), spawner, bridge)
    }
    fn new(
        data_dir: PathBuf,
        binary: Resolver,
        spawner: PiSpawner,
        bridge: PiBridgeServer,
    ) -> Arc<Self> {
        Arc::new(Self {
            sessions: Default::default(),
            bridge,
            agent_dir: super::binary::agent_dir(&data_dir),
            sandbox_dir: super::binary::sandbox_dir(&data_dir),
            binary,
            spawner,
        })
    }
    pub(crate) async fn clear_sessions(&self) {
        self.sessions.reset(false)
    }
    pub(crate) async fn shutdown(&self) {
        self.sessions.reset(true);
        self.bridge.shutdown();
    }
    pub(super) fn command(&self, binary: Option<&Path>) -> Result<Command> {
        std::fs::create_dir_all(&self.agent_dir)?;
        std::fs::create_dir_all(&self.sandbox_dir)?;
        let mut cmd = Command::new(match binary {
            Some(p) => p.to_owned(),
            None => (self.binary)()?,
        });
        super::binary::detach_console(&mut cmd);
        cmd.current_dir(&self.sandbox_dir)
            .env("PI_CODING_AGENT_DIR", &self.agent_dir)
            .args([
                "--mode",
                "rpc",
                "--no-session",
                "--no-builtin-tools",
                "--no-mcp",
                "--no-extensions",
                "--no-skills",
                "--no-prompt-templates",
                "--no-themes",
                "--no-context-files",
            ]);
        Ok(cmd)
    }
    pub(super) fn spawn(&self, cmd: Command) -> Result<PiRpcConnection> {
        (self.spawner)(cmd)
    }
    pub(crate) async fn discover_models(&self, binary: &Path) -> Result<Vec<PiModel>> {
        let mut rpc = self.spawn(self.command(Some(binary))?)?;
        let response =
            tokio::time::timeout(Duration::from_secs(30), rpc.get_available_models()).await;
        rpc.shutdown_and_kill().await;
        let data =
            response.map_err(|_| Error::Provider("Pi model discovery timed out".into()))??;
        let entries = data["models"]
            .as_array()
            .ok_or_else(|| Error::Provider("Pi model discovery returned no models array".into()))?;
        let defaults = default_ultra_models();
        let mut models = Vec::new();
        for m in entries.iter().filter(|m| m["provider"] == PI_PROVIDER_ID) {
            let id = m["id"]
                .as_str()
                .ok_or_else(|| Error::Provider("Pi model has no ID".into()))?;
            let efforts = if m["reasoning"] == true && m["thinkingLevelMap"].is_object() {
                ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
                    .into_iter()
                    .filter(|level| match m["thinkingLevelMap"].get(*level) {
                        Some(v) => v.is_string(),
                        None => !matches!(*level, "xhigh" | "max"),
                    })
                    .map(str::to_owned)
                    .collect()
            } else if m["reasoning"] == true {
                m["thinkingLevels"]
                    .as_array()
                    .map(|xs| {
                        xs.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .or_else(|| {
                        defaults
                            .iter()
                            .find(|v| v.id == id)
                            .map(|v| v.efforts.clone())
                    })
                    .unwrap_or_default()
            } else {
                vec![]
            };
            models.push(PiModel {
                id: id.into(),
                name: m["name"].as_str().map(str::to_owned),
                efforts,
                context_window: m["contextWindow"].as_u64(),
                supports_images: m["input"]
                    .as_array()
                    .is_some_and(|xs| xs.iter().any(|x| x == "image")),
            });
        }
        Ok(if models.is_empty() { defaults } else { models })
    }
}
pub(crate) struct PiProvider {
    pool: Arc<PiPool>,
    recorder: Option<CallRecorder>,
}
impl PiProvider {
    pub(crate) fn new(pool: Arc<PiPool>) -> Self {
        Self {
            pool,
            recorder: None,
        }
    }
    pub(crate) fn with_recorder(mut self, recorder: Option<CallRecorder>) -> Self {
        self.recorder = recorder;
        self
    }
}
impl Provider for PiProvider {
    fn stream(&self, invocation: ModelInvocation, cancel: CancellationToken) -> ProviderStream {
        let (tx, rx) = mpsc::channel(128);
        let pool = self.pool.clone();
        let recorder = self.recorder.clone();
        tokio::spawn(async move {
            if let Err(e) = proxy::run_invocation(pool, invocation, recorder, cancel, &tx).await {
                if !matches!(e, Error::Cancelled) {
                    let _ = tx.send(Err(e)).await;
                }
            }
        });
        Box::pin(ReceiverStream::new(rx))
    }
}
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        model::{
            ContentPart, ModelRequest, ModelSpec, ProjectedContent, ProjectedMessage, PromptSpec,
            Role, ToolDefinition, ToolResultContent,
        },
        provider::{FinishReason, ModelEvent},
    };
    use futures_util::TryStreamExt;
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};
    const PEER: &str = r#"#!/usr/bin/env node
(async()=>{
 const fs=require("node:fs"),assert=require("node:assert/strict");
 const args=process.argv.slice(2), state=process.env.PI_CODING_AGENT_DIR;
 const send=v=>process.stdout.write(JSON.stringify(v)+"\r\n");
 const tools=[];if(args.includes("--extension")){
   const register=(await import(require("node:url").pathToFileURL(args[args.indexOf("--extension")+1]))).default;
   register({registerTool:t=>tools.push(t)});
   assert(args.includes("--no-builtin-tools") && args.includes("--no-context-files"));
   assert(fs.readFileSync(args[args.indexOf("--system-prompt")+1],"utf8").startsWith("rules"));
   fs.appendFileSync(state+"/spawns",JSON.stringify({pid:process.pid,url:process.env.BYOK_PI_BRIDGE_URL,token:process.env.BYOK_PI_BRIDGE_TOKEN})+"\n");
 }
 const usage={input:7,output:3,cacheRead:11,cacheWrite:5};
 const end=(stopReason,content=[])=>send({type:"message_end",message:{role:"assistant",stopReason,content,usage}});
 const delta=(type,delta)=>send({type:"message_update",assistantMessageEvent:{type,delta}});
 for await(const line of require("node:readline").createInterface({input:process.stdin})){
 const q=JSON.parse(line);if(q.type==="abort")break;
 const reply=data=>send({id:q.id,type:"response",command:q.type,success:true,data});
 if(q.type==="get_available_models"){reply({models:[{provider:"other",id:"omit"},{provider:"google-ai-ultra",id:"gemini-4-neon",contextWindow:900,reasoning:true,input:["text","image"]}]});continue;}
 assert.equal(q.type,"prompt");reply({disposition:"started"});
 if(q.message==="error"){send({type:"message_end",message:{role:"assistant",stopReason:"error",errorMessage:"upstream rejected the turn"}});continue;}
 if(q.message==="tools"){
 assert.equal(tools[0].name,"cursor.look-up");assert.deepEqual(tools[0].parameters,{type:"object",properties:{},additionalProperties:true});
 end("toolUse",["raw1","raw2"].map(id=>({type:"toolCall",id})));
 const [a,b]=await Promise.all(["raw1","raw2"].map((id,i)=>tools[0].execute(id,{i})));
 assert.equal(a.isError,false);assert.equal(a.content[0].text,"returned");assert.equal(a.content[1].data,"AQI=");assert.equal(b.isError,true);assert.match(b.content[0].text,/not provided/);
 const c=await tools[0].execute("aborted",{},AbortSignal.abort());assert(c.isError);assert.equal(c.content[0].type,"text");
 }else if(q.message==="next"){assert.equal(q.images[0].data,"AQI=");}
 else {assert.equal(q.message,"first");}
 delta("thinking_delta","reason");delta("text_delta","one\u2028two\u2029three");
 end("length");send({type:"agent_settled"});
 }
})().catch(e=>{console.error(e);process.exit(1)});
"#;
    async fn fixture() -> (tempfile::TempDir, Arc<PiPool>, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("pi-test.cjs");
        fs::write(&bin, PEER).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let b = bin.clone();
        let pool = PiPool::managed(
            dir.path().into(),
            Arc::new(move || Ok(b.clone())),
            PiBridgeServer::start().await.unwrap(),
        );
        (dir, pool, bin)
    }
    fn message(t: &str) -> ProjectedMessage {
        ProjectedMessage {
            message_id: "m".into(),
            role: Role::User,
            content: ProjectedContent::Parts(vec![ContentPart::Text { text: t.into() }]),
        }
    }
    fn invocation(t: &str) -> ModelInvocation {
        ModelInvocation {
            call_id: "call".into(),
            run_id: "run".into(),
            conversation_id: "cid".into(),
            provider_call_index: 0,
            request: ModelRequest {
                model: ModelSpec::new("gemini-4-neon"),
                prompt: PromptSpec {
                    instructions: "rules".into(),
                    tools: vec![ToolDefinition {
                        name: "cursor.look-up".into(),
                        description: "lookup".into(),
                        parameters: Value::Null,
                    }],
                },
                history: vec![message(t)],
            },
        }
    }
    async fn collect(
        pool: &Arc<PiPool>,
        i: ModelInvocation,
        cancel: CancellationToken,
    ) -> Vec<ModelEvent> {
        tokio::time::timeout(
            Duration::from_secs(10),
            PiProvider::new(pool.clone())
                .stream(i, cancel)
                .try_collect(),
        )
        .await
        .unwrap()
        .unwrap()
    }
    fn assert_final(events: &[ModelEvent]) {
        assert!(events.contains(&ModelEvent::ThinkingDelta("reason".into())));
        assert!(events.contains(&ModelEvent::TextDelta("one\u{2028}two\u{2029}three".into())));
        assert!(events.iter().any(|e|matches!(e,ModelEvent::Usage(u) if (u.input_tokens,u.output_tokens,u.cache_read_tokens,u.cache_write_tokens,u.context_input_tokens)==(Some(7),Some(3),Some(11),Some(5),Some(23)))));
        assert_eq!(events.last(), Some(&ModelEvent::Done(FinishReason::Length)));
    }
    #[tokio::test]
    async fn reports_fresh_cached_and_output_tokens_and_reuses_only_the_user_delta() {
        let (_dir, p, _) = fixture().await;
        let mut i = invocation("first");
        assert_final(&collect(&p, i.clone(), CancellationToken::new()).await);
        i.request.history.push(ProjectedMessage {
            message_id: "a".into(),
            role: Role::Assistant,
            content: ProjectedContent::Assistant {
                text: "one\u{2028}two\u{2029}three".into(),
                thinking: "".into(),
                calls: vec![],
                replay_state: None,
            },
        });
        let mut m = message("next");
        if let ProjectedContent::Parts(ps) = &mut m.content {
            ps.push(ContentPart::Image {
                mime_type: "image/png".into(),
                data: vec![1, 2],
            });
        }
        i.request.history.push(m);
        assert_final(&collect(&p, i, CancellationToken::new()).await);
        assert_eq!(
            fs::read_to_string(p.agent_dir.join("spawns"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        p.shutdown().await;
    }
    #[tokio::test]
    async fn node_extension_roundtrips_parallel_tools_images_and_missing_results() {
        let (_dir, p, _) = fixture().await;
        let mut i = invocation("tools");
        i.conversation_id = "external-api:first".into();
        let events = collect(&p, i.clone(), CancellationToken::new()).await;
        assert_eq!(
            events.last(),
            Some(&ModelEvent::Done(FinishReason::ToolUse))
        );
        let ids: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ModelEvent::ToolCallStart { call_id, name, .. } => {
                    assert_eq!(name, "cursor.look-up");
                    assert!(call_id.starts_with("call_pi_"));
                    Some(call_id.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        i.conversation_id = "external-api:next".into();
        i.request.history.push(ProjectedMessage {
            message_id: "r".into(),
            role: Role::Tool,
            content: ProjectedContent::ToolResult(ToolResultContent {
                call_id: ids[0].clone(),
                name: "cursor.look-up".into(),
                content: "returned".into(),
                provider_parts: vec![ContentPart::Image {
                    mime_type: "image/png".into(),
                    data: vec![1, 2],
                }],
                image: None,
                is_error: false,
            }),
        });
        assert_final(&collect(&p, i, CancellationToken::new()).await);
        p.shutdown().await;
    }
    #[tokio::test]
    async fn cancellation_retires_suspended_process_waiters_and_endpoint() {
        let (_dir, p, _) = fixture().await;
        let cancel = CancellationToken::new();
        collect(&p, invocation("tools"), cancel.clone()).await;
        let info: Value =
            serde_json::from_str(&fs::read_to_string(p.agent_dir.join("spawns")).unwrap()).unwrap();
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if !Command::new("kill")
                    .args(["-0", &info["pid"].to_string()])
                    .output()
                    .await
                    .unwrap()
                    .status
                    .success()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let response = reqwest::Client::new()
            .post(info["url"].as_str().unwrap())
            .bearer_auth(info["token"].as_str().unwrap())
            .json(&json!({"name":"cursor.look-up","toolCallId":"probe","arguments":{}}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
        p.shutdown().await;
    }
    #[tokio::test]
    async fn assistant_error_is_not_reported_as_normal_completion() {
        let (_dir, p, _) = fixture().await;
        let result = PiProvider::new(p.clone())
            .stream(invocation("error"), CancellationToken::new())
            .try_collect::<Vec<_>>()
            .await;
        assert!(
            matches!(result,Err(Error::Provider(message)) if message=="upstream rejected the turn")
        );
        p.shutdown().await;
    }
    #[tokio::test]
    async fn discovery_only_returns_google_ai_ultra_models() {
        let (dir, managed, b) = fixture().await;
        let p = PiPool::with_spawner(
            dir.path().into(),
            Arc::new(|cmd| {
                assert!(!cmd.as_std().get_args().any(|arg| arg == "--extension"));
                PiRpcConnection::spawn(cmd)
            }),
            managed.bridge.clone(),
        );
        let m = p.discover_models(&b).await.unwrap();
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].id, "gemini-4-neon");
        assert_eq!(m[0].context_window, Some(900));
        assert!(m[0].supports_images);
        assert!(m[0].efforts.contains(&"high".into()));
        p.shutdown().await;
    }
}
