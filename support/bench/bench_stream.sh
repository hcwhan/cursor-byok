#!/usr/bin/env bash
# Runs the streaming, recording, and storage workload against a Git revision or the working server.
set -euo pipefail
umask 077
root=$(cd "$(dirname "$0")/../.." && pwd -P)
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target}"
mkdir -p "$CARGO_TARGET_DIR"
tmp=$(mktemp -d "$CARGO_TARGET_DIR/bench-stream.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
server=$root/server
if [[ $# -gt 0 ]]; then
  revision=$(git -C "$root" rev-parse --verify --end-of-options "$1^{commit}")
  mkdir "$tmp/base"
  if git -C "$root" cat-file -e "$revision:crates/proxy-tunnel" 2>/dev/null; then
    tunnel_crate=crates/proxy-tunnel
  else
    tunnel_crate=crates/remote-link
  fi
  git -C "$root" archive "$revision" server "$tunnel_crate" protocols/cursor Cargo.lock | tar -x -C "$tmp/base"
  server=$tmp/base/server
fi
mkdir -p "$tmp/src" "$tmp/home" "$tmp/tmp"
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$tmp/home" TMPDIR="$tmp/tmp" XDG_CONFIG_HOME="$tmp/home/config" XDG_CACHE_HOME="$tmp/home/cache" CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0
unset CURSOR_DATABASE_URL CURSOR_CONTROL_ADDR
cp "$(dirname "$server")/Cargo.lock" "$tmp/Cargo.lock"
cat >"$tmp/Cargo.toml" <<EOF
[workspace]
[package]
name = "moonshot-stream-bench"
version = "0.0.0"
edition = "2021"
[dependencies]
cursor-server = {path = "$server"}
axum = "0.8"
bytes = "1"
futures-util = "0.3"
reqwest = {version = "0.12", default-features = false}
sqlx = {version = "0.8", features = ["sqlite","runtime-tokio"]}
tokio = {version = "1", features = ["macros","rt","net"]}
EOF
cat >"$tmp/src/main.rs" <<'RS'
use std::{alloc::{GlobalAlloc,Layout,System}, sync::atomic::{AtomicU64,Ordering::Relaxed}, time::{Duration,Instant}, path::PathBuf};
use cursor_server::{config::{ProviderConfig,ProviderKind}, model::*, provider::{Provider,OpenAiChatProvider,ModelEvent}, store::Store};
use futures_util::StreamExt;
struct Count;
static N:AtomicU64=AtomicU64::new(0);
static BYTES:AtomicU64=AtomicU64::new(0);
#[global_allocator] static ALLOC:Count=Count;
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self,l:Layout)->*mut u8 {N.fetch_add(1,Relaxed); BYTES.fetch_add(l.size() as u64,Relaxed); System.alloc(l)}
    unsafe fn dealloc(&self,p:*mut u8,l:Layout){System.dealloc(p,l)}
    unsafe fn realloc(&self,p:*mut u8,l:Layout,n:usize)->*mut u8 {N.fetch_add(1,Relaxed); BYTES.fetch_add(n as u64,Relaxed); System.realloc(p,l,n)}
}
struct Sample(Instant,u64,u64);
impl Sample {
    fn start()->Self{Self(Instant::now(),N.load(Relaxed),BYTES.load(Relaxed))}
    fn end(self, name:&str, n:usize){let us=self.0.elapsed().as_secs_f64()*1e6;let a=N.load(Relaxed)-self.1;let b=BYTES.load(Relaxed)-self.2;
      println!("{name} units={n} us={us:.1} units_per_sec={:.1} us_per_unit={:.2} allocations={a} allocated_bytes={b}",n as f64*1e6/us,us/n as f64);}
}
// A pooled connection can close asynchronously. Checkpoint explicitly before
// copying the seed or measuring a file: otherwise some bytes still live in WAL.
async fn durable_size(db:&Store, file:&std::path::Path) -> u64 {
    let (busy,_,_):(i64,i64,i64) = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)").fetch_one(db.pool()).await.unwrap();
    assert_eq!(busy,0);
    let pages:i64=sqlx::query_scalar("SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()").fetch_one(db.pool()).await.unwrap();
    let bytes=file.metadata().unwrap().len(); assert_eq!(pages as u64,bytes);
    db.pool().close().await; bytes
}
const EVENTS:usize=2048; const ROUNDS:usize=32;
#[tokio::main(flavor="current_thread")]
async fn main(){
    let frame="data: {\"choices\":[{\"delta\":{\"content\":\"some visible text\"}}]}\n\n";
    let body=bytes::Bytes::from(frame.repeat(EVENTS)+"data: [DONE]\n\n");
    let app=axum::Router::new().fallback(move||{let b=body.clone(); async move{([("content-type","text/event-stream")], b)}});
    let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();let addr=listener.local_addr().unwrap();
    let http=tokio::spawn(async move{axum::serve(listener,app).await.unwrap()});
    let provider=OpenAiChatProvider::new(reqwest::Client::builder().no_proxy().build().unwrap(),ProviderConfig{
      kind:ProviderKind::OpenAiChat, request_url:format!("http://{addr}"),api_key:String::new(),custom_headers:Default::default(),max_output_tokens:None,request_timeout:Duration::from_secs(30),allowed_body_fields:None});
    let dir=PathBuf::from(std::env::var_os("TMPDIR").unwrap());
    let seed=dir.join("seed.db");let db=Store::connect(&format!("sqlite://{}",seed.display())).await.unwrap();
    let conv=ConversationId::new("bench");let history=(0..512).map(|i|CanonicalMessage::text(format!("seed-{i}"),Role::User,Origin::User,"a".repeat(512))).collect::<Vec<_>>();
    let head=db.import_checkpoint(&conv,&history).await.unwrap();
    let counts:(i64,i64)=sqlx::query_as("SELECT (SELECT COUNT(*) FROM messages),(SELECT COUNT(*) FROM conversation_checkpoints)").fetch_one(db.pool()).await.unwrap();
    assert_eq!(counts,(512,2));
    println!("seed messages={} checkpoints={} db_bytes={}",counts.0,counts.1,durable_size(&db,&seed).await);
    for trial in 0..=5 {
      println!("trial={trial} (0 is warmup)");
      let sample=Sample::start();
      let mut events=provider.stream(ModelInvocation {call_id:"c".into(),run_id:"r".into(),conversation_id:"b".into(),provider_call_index:0,request:ModelRequest{model:ModelSpec::new("bench"),prompt:PromptSpec{instructions:String::new(),tools:vec![]}, history:vec![]}}, Default::default());
      let mut deltas=0;while let Some(event)=events.next().await{if let ModelEvent::TextDelta(v)=event.unwrap(){assert_eq!(v,"some visible text");deltas+=1;}}
      assert_eq!(deltas,EVENTS);sample.end("sse_delta",EVENTS);
      let file=dir.join(format!("trial-{trial}.db"));std::fs::copy(&seed,&file).unwrap();
      let db=Store::connect(&format!("sqlite://{}",file.display())).await.unwrap();
      let run=RunId::new("r");db.claim_run(&PreparedRun{run_id:run.clone(),cursor_request_id:None,conversation_id:conv.clone(),kind:RunKind::Root,model:ModelSpec::new("bench"),prompt:PromptSpec{instructions:String::new(),tools:vec![]},initial_messages:vec![],action:RunAction::Start,base_checkpoint_id:head}).await.unwrap();
      let tail=(0..ROUNDS).map(|i|CanonicalMessage::text(format!("tail-{i}"),Role::User,Origin::Runtime,"b".repeat(256))).collect::<Vec<_>>();
      let sample=Sample::start();let mut current=head;
      for item in &tail {let (child,inserted)=db.append_message_once(&conv,&run,current,item).await.unwrap();assert!(inserted);current=child;}
      sample.end("append_once",ROUNDS);
      let sample=Sample::start();assert_eq!(db.match_checkpoint_prefix(&conv,head,&tail).await.unwrap(),(current,ROUNDS));sample.end("match_prefix",ROUNDS);
      let sample=Sample::start();
      for i in 0..ROUNDS {
        let id=format!("read-{i}");let round=ToolRoundId::new(format!("round-{i}"));
        db.create_tool_round(&round,&run,current,&ToolRoundAssistant{text:String::new(),thinking:String::new(),model_call_id:id.clone(),replay_state:None},&[ToolCall{index:0,call_id:id.clone(),model_call_id:id.clone(),name:"Read".into(),arguments_text:"{}".into(),arguments:Default::default(),argument_error:None}],None).await.unwrap();
        current=db.commit_tool_result(&conv,&run,&round,&ToolResult{call_id:id,content:"r".repeat(256),is_error:false,parts:vec![],image:None}).await.unwrap().checkpoint_id;
      }
      sample.end("commit_tool_round",ROUNDS);
      let rows:(i64,i64)=sqlx::query_as("SELECT (SELECT COUNT(*) FROM messages),(SELECT COUNT(*) FROM conversation_checkpoints)").fetch_one(db.pool()).await.unwrap();
      assert_eq!(rows,(512+3*ROUNDS as i64,2+2*ROUNDS as i64));
      sqlx::raw_sql("CREATE TABLE bench_flush(call_id TEXT); CREATE TRIGGER count_flush AFTER UPDATE OF stream_event_count ON llm_calls BEGIN INSERT INTO bench_flush VALUES(new.call_id); END").execute(db.pool()).await.unwrap();
      for detailed in [false,true] {
        db.set_detailed_logging(detailed).await.unwrap();
        let id=format!("chunk-{detailed}");
        let recorder=cursor_server::provider::CallRecorder::start(db.clone(), NewLlmCall{
          call_id:id.clone(),run_id:"r".into(),conversation_id:"bench".into(),provider_call_index:0,model_hash:"bench".into(),
          provider_type:ProviderType::OpenAiChat,provider_url:"local".into(),request_type:ProviderType::OpenAiChat,
          request_url:"local".into(),model_id:"bench".into(),display_name:"bench".into(),reasoning_effort:None,fast:false,message_count:1,tool_count:0,detailed,
        }).await.unwrap();
        let data=[b'x';128];let sample=Sample::start();
        for _ in 0..EVENTS {recorder.response_chunk(&data).await.unwrap();}
        recorder.completed(cursor_server::provider::FinishReason::Stop).await.unwrap();
        sample.end(if detailed {"record_detailed"} else {"record_metrics"},EVENTS);
        let totals:(i64,i64,String)=sqlx::query_as("SELECT stream_event_count,response_bytes,status FROM llm_calls WHERE call_id=?").bind(&id).fetch_one(db.pool()).await.unwrap();
        assert_eq!(totals,(EVENTS as i64,(EVENTS*data.len()) as i64,"completed".into()));
        let chunks:i64=sqlx::query_scalar("SELECT COUNT(*) FROM llm_call_response_chunks WHERE call_id=?").bind(&id).fetch_one(db.pool()).await.unwrap();
        assert_eq!(chunks,if detailed {EVENTS as i64} else {0});
        let writes:i64=sqlx::query_scalar("SELECT COUNT(*) FROM bench_flush WHERE call_id=?").bind(&id).fetch_one(db.pool()).await.unwrap();
        println!("recorder detailed={detailed} chunk_rows={chunks} batches={writes}");
      }
      let ok:String=sqlx::query_scalar("PRAGMA quick_check").fetch_one(db.pool()).await.unwrap();assert_eq!(ok,"ok");
      println!("end messages={} checkpoints={} db_bytes={} quick_check={ok}",rows.0,rows.1,durable_size(&db,&file).await);
    }
    http.abort();
}
RS
cargo run --offline --quiet --manifest-path "$tmp/Cargo.toml"
