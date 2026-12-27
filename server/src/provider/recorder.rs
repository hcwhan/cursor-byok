//! Records provider requests, responses, usage, and timing.
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Instant,
};

use bytes::Bytes;
use tokio::sync::Mutex;

use crate::{
    model::{NewLlmCall, Usage},
    store::{BufferedLlmChunk, Store},
    Result,
};

use super::{is_valid_response_event, FinishReason, ModelEvent};

pub(super) fn recorded_headers(
    config: &crate::config::ProviderConfig,
    defaults: &[(&str, &str)],
) -> serde_json::Value {
    let mut output = serde_json::Map::new();
    for (name, value) in defaults {
        output.insert((*name).into(), (*value).into());
    }
    for (name, value) in &config.custom_headers {
        if crate::model::is_sensitive_header(name.as_str()) {
            continue;
        }
        if let Ok(value) = value.to_str() {
            output.insert(name.as_str().into(), value.into());
        }
    }
    serde_json::Value::Object(output)
}

#[derive(Clone)]
pub struct CallRecorder {
    inner: Arc<Inner>,
}

pub(super) struct CancelOnDrop {
    recorder: CallRecorder,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.recorder.is_finished() {
            return;
        }
        let recorder = self.recorder.clone();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                call_id = recorder.call_id(),
                "unfinished LLM call dropped outside Tokio runtime"
            );
            return;
        };
        runtime.spawn(async move {
            if let Err(error) = recorder.cancelled().await {
                tracing::warn!(call_id = recorder.call_id(), %error, "failed to mark dropped LLM call cancelled");
            }
        });
    }
}

struct Inner {
    store: Store,
    call_id: String,
    started: Instant,
    detailed: bool,
    buffer: Arc<Mutex<ChunkBuffer>>,
    finished: AtomicBool,
}

#[derive(Default)]
struct ChunkBuffer {
    next_seq: i64,
    chunks: Vec<BufferedLlmChunk>,
    shared: Vec<Bytes>,
    bytes: usize,
    first_chunk_at: Option<Instant>,
    first_text_recorded: bool,
    first_valid_recorded: bool,
}

const MAX_BUFFERED_CHUNKS: usize = 128;
const MAX_BUFFERED_BYTES: usize = 256 * 1024;
const MAX_BUFFER_AGE: std::time::Duration = std::time::Duration::from_millis(50);

impl CallRecorder {
    pub async fn start(store: Store, mut call: NewLlmCall) -> Result<Self> {
        call.detailed = store.detailed_logging().await?;
        store.start_llm_call(&call).await?;
        Ok(Self {
            inner: Arc::new(Inner {
                store,
                call_id: call.call_id,
                started: Instant::now(),
                detailed: call.detailed,
                buffer: Default::default(),
                finished: AtomicBool::new(false),
            }),
        })
    }

    pub fn detailed(&self) -> bool {
        self.inner.detailed
    }

    pub fn is_finished(&self) -> bool {
        self.inner.finished.load(Ordering::Acquire)
    }

    pub(super) fn cancel_on_drop(&self) -> CancelOnDrop {
        CancelOnDrop {
            recorder: self.clone(),
        }
    }

    pub async fn request(
        &self,
        headers: serde_json::Value,
        body: &serde_json::Value,
    ) -> Result<()> {
        let _guard = self.inner.buffer.lock().await;
        self.inner
            .store
            .record_llm_request(&self.inner.call_id, &headers, body, self.inner.detailed)
            .await?;
        Ok(())
    }

    pub async fn response_headers(&self, status: u16) -> Result<()> {
        let _guard = self.inner.buffer.lock().await;
        self.inner
            .store
            .record_llm_response_headers(
                &self.inner.call_id,
                elapsed_ms(self.inner.started),
                status,
            )
            .await
    }

    pub async fn response_chunk(&self, data: &[u8]) -> Result<()> {
        self.push_chunk(data.len(), || Bytes::copy_from_slice(data))
            .await
    }

    pub(super) async fn response_bytes(&self, data: &Bytes) -> Result<()> {
        self.push_chunk(data.len(), || data.clone()).await
    }

    async fn push_chunk(&self, len: usize, payload: impl FnOnce() -> Bytes) -> Result<()> {
        let mut buffer = self.inner.buffer.clone().lock_owned().await;
        if self.is_finished() {
            return Ok(());
        }
        let seq = buffer.next_seq;
        buffer.next_seq += 1;
        let first = buffer.chunks.is_empty();
        let started = *buffer.first_chunk_at.get_or_insert_with(Instant::now);
        buffer.bytes += len;
        buffer.chunks.push(BufferedLlmChunk::metrics(
            seq,
            elapsed_ms(self.inner.started),
            len,
        ));
        if self.detailed() {
            buffer.shared.push(payload());
        }
        if buffer.chunks.len() >= MAX_BUFFERED_CHUNKS
            || buffer.bytes >= MAX_BUFFERED_BYTES
            || started.elapsed() >= MAX_BUFFER_AGE
        {
            // A cancelled HTTP reader must not cancel SQLite between COMMIT and its reply.
            let recorder = self.clone();
            tokio::spawn(async move { recorder.flush_locked(&mut buffer).await })
                .await
                .map_err(|e| crate::Error::Store(format!("LLM chunk flush task failed: {e}")))??;
        } else if first {
            let recorder = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep_until((started + MAX_BUFFER_AGE).into()).await;
                let mut buffer = recorder.inner.buffer.lock().await;
                if buffer.chunks.first().is_some_and(|chunk| chunk.seq == seq) {
                    if let Err(error) = recorder.flush_locked(&mut buffer).await {
                        tracing::warn!(call_id = recorder.call_id(), %error, "failed to flush LLM response chunks");
                    }
                }
            });
        }
        Ok(())
    }

    pub async fn event(&self, event: &ModelEvent) -> Result<()> {
        if is_valid_response_event(event) {
            let mut buffer = self.inner.buffer.lock().await;
            if !buffer.first_valid_recorded {
                self.inner
                    .store
                    .record_llm_first_valid_response(self.call_id(), elapsed_ms(self.inner.started))
                    .await?;
                buffer.first_valid_recorded = true;
            }
            if !buffer.first_text_recorded
                && matches!(event, ModelEvent::TextDelta(s) if !s.trim().is_empty())
            {
                self.inner
                    .store
                    .record_llm_first_text(self.call_id(), elapsed_ms(self.inner.started))
                    .await?;
                buffer.first_text_recorded = true;
            }
        }
        match event {
            ModelEvent::Usage(usage) => self.usage(*usage).await,
            ModelEvent::Done(reason) => self.completed(*reason).await,
            _ => Ok(()),
        }
    }

    pub async fn usage(&self, usage: Usage) -> Result<()> {
        let _guard = self.inner.buffer.lock().await;
        self.inner
            .store
            .record_llm_usage(self.call_id(), usage)
            .await
    }

    pub async fn completed(&self, reason: FinishReason) -> Result<()> {
        self.finish("completed", Some(finish_reason(reason)), None, None)
            .await
    }

    pub async fn failed(&self, error: &crate::Error) -> Result<()> {
        self.finish(
            "error",
            None,
            Some(error_kind(error)),
            Some(&error.to_string()),
        )
        .await
    }

    pub async fn cancelled(&self) -> Result<()> {
        self.finish("cancelled", None, None, None).await
    }

    async fn finish(
        &self,
        status: &'static str,
        reason: Option<&'static str>,
        error_kind: Option<&'static str>,
        error_message: Option<&str>,
    ) -> Result<()> {
        if self.is_finished() {
            return Ok(());
        }
        let mut buffer = self.inner.buffer.clone().lock_owned().await;
        if self.is_finished() {
            return Ok(());
        }
        let error_message = error_message.map(str::to_owned);
        let recorder = self.clone();
        tokio::spawn(async move {
            recorder.flush_locked(&mut buffer).await?;
            recorder
                .inner
                .store
                .finish_llm_call(
                    recorder.call_id(),
                    status,
                    reason,
                    elapsed_ms(recorder.inner.started),
                    error_kind,
                    error_message.as_deref(),
                )
                .await?;
            recorder.inner.finished.store(true, Ordering::Release);
            Ok(())
        })
        .await
        .map_err(|e| crate::Error::Store(format!("LLM terminal write task failed: {e}")))?
    }

    async fn flush_locked(&self, buffer: &mut ChunkBuffer) -> Result<()> {
        if buffer.chunks.is_empty() {
            return Ok(());
        }
        // A failed transaction leaves its materialized prefix in place for retry.
        // Unique HTTP buffers can hand their allocation to SQLite after SSE consumed them.
        let start = buffer.chunks.len() - buffer.shared.len();
        for (chunk, bytes) in buffer.chunks[start..]
            .iter_mut()
            .zip(buffer.shared.drain(..))
        {
            chunk.data = Some(bytes.into());
        }
        self.inner
            .store
            .record_llm_chunks(self.call_id(), &buffer.chunks, self.detailed())
            .await?;
        buffer.chunks.clear();
        buffer.bytes = 0;
        buffer.first_chunk_at = None;
        Ok(())
    }

    fn call_id(&self) -> &str {
        &self.inner.call_id
    }
}

fn elapsed_ms(started: Instant) -> i64 {
    started.elapsed().as_millis().min(i64::MAX as u128) as i64
}

fn finish_reason(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop => "stop",
        FinishReason::Length => "length",
        FinishReason::ToolUse => "tool_use",
    }
}

fn error_kind(error: &crate::Error) -> &'static str {
    match error {
        crate::Error::Provider(_) | crate::Error::ProviderRefusal(_) | crate::Error::Http(_) => {
            "provider"
        }
        crate::Error::Cancelled => "cancelled",
        crate::Error::Database(_) | crate::Error::Store(_) => "store",
        _ => "internal",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{NewLlmCall, ProviderType};

    async fn fixture(detailed: bool) -> (tempfile::TempDir, Store, CallRecorder) {
        let (dir, store) = crate::store::testing::temp_store().await;
        store.set_detailed_logging(detailed).await.unwrap();
        let recorder = start(&store, "cancel-on-drop").await;
        (dir, store, recorder)
    }

    async fn start(store: &Store, id: &str) -> CallRecorder {
        CallRecorder::start(
            store.clone(),
            NewLlmCall {
                call_id: id.into(),
                run_id: "run".into(),
                conversation_id: "conversation".into(),
                provider_call_index: 0,
                model_hash: "fixture".into(),
                provider_type: ProviderType::OpenAiChat,
                provider_url: "https://example.com".into(),
                request_type: ProviderType::OpenAiChat,
                request_url: "https://example.com/v1/chat/completions".into(),
                model_id: "test-model".into(),
                display_name: "Test Model".into(),
                reasoning_effort: None,
                fast: false,
                message_count: 1,
                tool_count: 0,
                detailed: false,
            },
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn interrupted_chunk_commit_is_drained_before_the_final_status() {
        for detailed in [false, true] {
            let (directory, store, recorder) = fixture(detailed).await;
            let writer = store.writes.lock().await;
            let data = vec![42; MAX_BUFFERED_BYTES];
            {
                let mut record = Box::pin(recorder.response_chunk(&data));
                assert!(futures_util::poll!(&mut record).is_pending());
                // Simulate dropping the provider stream while its batch waits on a writer.
            }
            drop(writer);
            recorder.cancelled().await.unwrap();
            let reopened = Store::connect(&format!(
                "sqlite://{}",
                directory.path().join("test.db").display()
            ))
            .await
            .unwrap();
            let row: (String, i64, i64) = sqlx::query_as(
                "SELECT status, stream_event_count, response_bytes FROM llm_calls WHERE call_id = 'cancel-on-drop'"
            ).fetch_one(reopened.pool()).await.unwrap();
            assert_eq!(row, ("cancelled".to_owned(), 1, data.len() as i64));
            let chunks: Vec<Vec<u8>> = sqlx::query_scalar(
                "SELECT data FROM llm_call_response_chunks WHERE call_id = 'cancel-on-drop' ORDER BY seq"
            ).fetch_all(reopened.pool()).await.unwrap();
            if detailed {
                assert_eq!(chunks, [data]);
            } else {
                assert!(chunks.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn dropping_a_terminal_write_in_progress_keeps_its_intended_status() {
        let (_dir, store, recorder) = fixture(true).await;
        recorder
            .response_bytes(&Bytes::from_static(b"last event"))
            .await
            .unwrap();
        let guard = recorder.cancel_on_drop();
        let writer = store.writes.lock().await;
        {
            let mut finish = Box::pin(recorder.completed(FinishReason::Stop));
            assert!(futures_util::poll!(&mut finish).is_pending());
        }
        drop(guard);
        drop(writer);
        // Fences both the already-started completion and the fallback cancellation.
        recorder.cancelled().await.unwrap();
        let row: (String, Option<String>, i64) = sqlx::query_as(
            "SELECT status, finish_reason, stream_event_count FROM llm_calls WHERE call_id = 'cancel-on-drop'"
        ).fetch_one(store.pool()).await.unwrap();
        assert_eq!(row, ("completed".into(), Some("stop".into()), 1));
    }

    #[tokio::test]
    async fn restart_preserves_completed_calls_and_interrupts_only_unfinished_work() {
        const CHILD: &str = "CURSOR_TEST_RECORDER_ABRUPT_EXIT";
        if std::env::var_os(CHILD).is_some() {
            let store = Store::connect("sqlite://restart.db").await.unwrap();
            store.set_detailed_logging(true).await.unwrap();
            for id in ["done", "in-flight"] {
                let recorder = start(&store, id).await;
                recorder
                    .response_chunk(&vec![0; MAX_BUFFERED_BYTES])
                    .await
                    .unwrap();
                if id == "done" {
                    recorder.completed(FinishReason::Stop).await.unwrap();
                } else {
                    // No recorder, runtime or SQLite destructors get a chance to run.
                    std::process::exit(23);
                }
            }
            unreachable!();
        }
        let dir = tempfile::tempdir().unwrap();
        let status = tokio::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact").arg("provider::recorder::tests::restart_preserves_completed_calls_and_interrupts_only_unfinished_work")
            .current_dir(dir.path()).env(CHILD, "1").env("HOME", dir.path())
            .output().await.unwrap().status;
        assert_eq!(status.code(), Some(23));
        let db = Store::connect(&format!(
            "sqlite://{}",
            dir.path().join("restart.db").display()
        ))
        .await
        .unwrap();
        assert_eq!(db.recover_interrupted_runs().await.unwrap(), (0, 1, 0));
        assert_eq!(db.recover_interrupted_runs().await.unwrap(), (0, 0, 0));
        let rows: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT l.call_id, l.status, LENGTH(c.data) FROM llm_calls l
             JOIN llm_call_response_chunks c USING (call_id) ORDER BY l.call_id",
        )
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(
            rows,
            [
                ("done".into(), "completed".into(), MAX_BUFFERED_BYTES as i64),
                (
                    "in-flight".into(),
                    "interrupted".into(),
                    MAX_BUFFERED_BYTES as i64
                ),
            ]
        );
    }

    #[tokio::test]
    async fn dropping_an_unfinished_call_guard_marks_the_call_cancelled() {
        let (_directory, store, recorder) = fixture(false).await;
        drop(recorder.cancel_on_drop());

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            let status: String =
                sqlx::query_scalar("SELECT status FROM llm_calls WHERE call_id = ?")
                    .bind("cancel-on-drop")
                    .fetch_one(store.pool())
                    .await
                    .unwrap();
            if status == "cancelled" {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "unfinished recorder stayed running after its stream was dropped"
            );
            tokio::task::yield_now().await;
        }
    }
}
