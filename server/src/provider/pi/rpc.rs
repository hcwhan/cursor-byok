//! Exchanges LF-framed Pi RPC commands, responses and unsolicited events over stdio.
use crate::{Error, Result};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::{collections::VecDeque, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{mpsc, Mutex as AsyncMutex},
};

pub(crate) type PiRpcEvent = Value;
pub(crate) struct PiRpcConnection {
    child: Child,
    stdin: Arc<AsyncMutex<ChildStdin>>,
    frames: mpsc::Receiver<Result<Value>>,
    events: VecDeque<PiRpcEvent>,
    stderr: Arc<Mutex<VecDeque<u8>>>,
    serial: u64,
}
impl PiRpcConnection {
    pub(crate) fn spawn(mut cmd: Command) -> Result<Self> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| Error::Provider(format!("cannot launch Pi: {e}")))?;
        let stdin = Arc::new(AsyncMutex::new(child.stdin.take().unwrap()));
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut err = child.stderr.take().unwrap();
        let stderr = Arc::new(Mutex::new(VecDeque::new()));
        let tail = stderr.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buf = [0; 1024];
            while let Ok(n) = err.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let mut t = tail.lock();
                t.extend(&buf[..n]);
                let remove = t.len().saturating_sub(4096);
                t.drain(..remove);
            }
        });
        let (tx, frames) = mpsc::channel(128);
        let writer = stdin.clone();
        tokio::spawn(async move {
            let read = async {
                let mut frame = Vec::new();
                while stdout.read_until(b'\n', &mut frame).await? != 0 {
                    let line = frame.strip_suffix(b"\n").unwrap_or(&frame);
                    let record =
                        serde_json::from_slice::<Value>(line.strip_suffix(b"\r").unwrap_or(line));
                    frame.clear();
                    let Ok(v) = record else {
                        tracing::debug!("Pi emitted a non-JSON line");
                        continue;
                    };
                    if v["type"] == "extension_ui_request"
                        && matches!(
                            v["method"].as_str(),
                            Some("select" | "confirm" | "input" | "editor")
                        )
                    {
                        write(
                            &writer,
                            json!({"type":"extension_ui_response","id":v["id"],"cancelled":true}),
                        )
                        .await?;
                    } else if tx.send(Ok(v)).await.is_err() {
                        break;
                    }
                }
                Ok::<_, Error>(())
            }
            .await;
            if let Err(e) = read {
                let _ = tx.send(Err(e)).await;
            }
        });
        Ok(Self {
            child,
            stdin,
            frames,
            events: VecDeque::new(),
            stderr,
            serial: 0,
        })
    }
    async fn send(&mut self, v: Value) -> Result<()> {
        write(&self.stdin, v).await
    }
    async fn read(&mut self) -> Result<Value> {
        self.frames.recv().await.unwrap_or_else(|| {
            Err(Error::Provider(format!(
                "Pi closed stdout: {}",
                String::from_utf8_lossy(self.stderr.lock().make_contiguous())
            )))
        })
    }
    pub(super) fn is_closed(&self) -> bool {
        self.frames.is_closed()
    }
    pub(crate) async fn event(&mut self) -> Result<Value> {
        if let Some(v) = self.events.pop_front() {
            return Ok(v);
        }
        self.read().await
    }
    pub(crate) async fn request(&mut self, mut cmd: Value) -> Result<Value> {
        self.serial += 1;
        let id = self.serial.to_string();
        cmd["id"] = json!(id);
        self.send(cmd).await?;
        loop {
            let v = self.read().await?;
            if v["type"] == "response" && v["id"] == id {
                if v["success"] != true {
                    return Err(Error::Provider(format!(
                        "Pi {}: {}",
                        v["command"], v["error"]
                    )));
                }
                return Ok(v["data"].clone());
            }
            self.events.push_back(v)
        }
    }
    pub(crate) async fn prompt(&mut self, message: String, images: Vec<Value>) -> Result<()> {
        let response = self
            .request(json!({"type":"prompt","message":message,"images":images}))
            .await?;
        if response["disposition"] == "handled" {
            return Err(Error::Provider(
                "Pi handled the prompt without starting a model turn".into(),
            ));
        }
        Ok(())
    }
    pub(crate) async fn abort(&mut self) -> Result<()> {
        self.send(json!({"type":"abort"})).await
    }
    pub(crate) async fn get_available_models(&mut self) -> Result<Value> {
        self.request(json!({"type":"get_available_models"})).await
    }
    #[allow(dead_code)] // Available for explicit RPC model switches; new sessions use CLI flags.
    pub(crate) async fn set_model(&mut self, provider: &str, model_id: &str) -> Result<Value> {
        self.request(json!({"type":"set_model","provider":provider,"modelId":model_id}))
            .await
    }
    #[allow(dead_code)]
    pub(crate) async fn set_thinking_level(&mut self, level: &str) -> Result<Value> {
        self.request(json!({"type":"set_thinking_level","level":level}))
            .await
    }
    pub(crate) async fn shutdown_and_kill(&mut self) {
        let _ = tokio::time::timeout(Duration::from_millis(100), self.abort()).await;
        let _ = self.child.kill().await;
    }
}

async fn write(stdin: &AsyncMutex<ChildStdin>, v: Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(&v)?;
    bytes.push(10);
    let mut w = stdin.lock().await;
    w.write_all(&bytes).await?;
    w.flush().await?;
    Ok(())
}
