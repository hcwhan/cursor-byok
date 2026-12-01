//! Replays at most one completed long-context call after the conversation goes idle.

use std::{collections::VecDeque, sync::Arc, time::Duration};

use futures_util::StreamExt;
use parking_lot::Mutex;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::{
    model::{ModelInvocation, Usage},
    provider::Provider,
    store::Store,
};

const IDLE: Duration = Duration::from_secs(15 * 60);
const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PENDING: usize = 8;

#[derive(Clone)]
pub(crate) struct CacheWarmup {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    provider: Arc<dyn Provider>,
    pending: Mutex<VecDeque<(String, CancellationToken)>>,
    stop: CancellationToken,
    slot: Semaphore,
    idle: Duration,
}

impl CacheWarmup {
    pub(crate) fn new(store: Store, provider: Arc<dyn Provider>) -> Self {
        Self::with_idle(store, provider, IDLE)
    }

    fn with_idle(store: Store, provider: Arc<dyn Provider>, idle: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                provider,
                pending: Mutex::new(VecDeque::new()),
                stop: CancellationToken::new(),
                slot: Semaphore::new(1),
                idle,
            }),
        }
    }

    pub(crate) fn cancel(&self, conversation_id: &str) {
        let mut queue = self.inner.pending.lock();
        if let Some(index) = queue.iter().position(|(id, _)| id == conversation_id) {
            queue.remove(index).unwrap().1.cancel();
        }
    }

    pub(crate) fn shutdown(&self) {
        self.inner.stop.cancel();
        self.inner.pending.lock().clear();
    }

    pub(crate) async fn schedule(&self, mut invocation: ModelInvocation, usage: Option<Usage>) {
        if !usage.is_some_and(cacheable)
            || !self
                .inner
                .store
                .cache_warmup_enabled()
                .await
                .unwrap_or(false)
        {
            return;
        }
        let model_id = &invocation.request.model.model_id;
        let Ok(Some(model)) = self.inner.store.configured_model(model_id).await else {
            return;
        };
        let inner = self.inner.clone();
        let token = inner.stop.child_token();
        let conversation_id = invocation.conversation_id.clone();
        {
            let mut queue = inner.pending.lock();
            if let Some(index) = queue.iter().position(|(id, _)| id == &conversation_id) {
                queue.remove(index).unwrap().1.cancel();
            }
            while queue.len() >= MAX_PENDING {
                queue.pop_front().unwrap().1.cancel();
            }
            queue.push_back((conversation_id, token.clone()));
        }
        invocation.call_id.push_str(":cache-warmup");
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(inner.idle) => {}
            }
            let Ok(_permit) = inner.slot.try_acquire() else {
                return;
            };
            if !inner.store.cache_warmup_enabled().await.unwrap_or(false) || token.is_cancelled() {
                return;
            }
            let Ok(Some(current)) = inner
                .store
                .configured_model(&invocation.request.model.model_id)
                .await
            else {
                return;
            };
            if model.updated_at_ms != current.updated_at_ms
                || model.request_url().ok() != current.request_url().ok()
                || model.model_id != current.model_id
                || model.provider_type() != current.provider_type()
                || token.is_cancelled()
            {
                return;
            }
            // Drain the stream so the ordinary recorder captures all billed usage. No model output reaches the Agent loop.
            let replay = async {
                let mut stream = inner.provider.stream(invocation, token.clone());
                while let Some(event) = stream.next().await {
                    if let Err(error) = event {
                        tracing::debug!(%error, "cache warmup provider call failed");
                        break;
                    }
                }
            };
            tokio::select! {
                biased;
                _ = token.cancelled() => {},
                _ = tokio::time::sleep(TIMEOUT) => token.cancel(),
                _ = replay => {},
            }
        });
    }
}

fn cacheable(usage: Usage) -> bool {
    usage.measured_context_tokens().is_some_and(|n| n >= 25_000)
        && usage.cache_read_tokens.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::model::{ModelRequest, ModelSpec, PromptSpec};
    use crate::provider::{ModelEvent, ProviderStream};
    use tokio::sync::mpsc;

    struct Recorded(mpsc::UnboundedSender<ModelInvocation>);
    impl Provider for Recorded {
        fn stream(&self, invocation: ModelInvocation, _: CancellationToken) -> ProviderStream {
            let _ = self.0.send(invocation);
            Box::pin(futures_util::stream::iter([Ok(ModelEvent::TextDelta(
                "discard this".into(),
            ))]))
        }
    }

    async fn fixture() -> (
        CacheWarmup,
        mpsc::UnboundedReceiver<ModelInvocation>,
        ModelInvocation,
    ) {
        let store = Store::connect("sqlite::memory:").await.unwrap();
        let model = store.create_model(&serde_json::from_value(serde_json::json!({
            "type": "openai", "display_name": "Test", "model_id": "test", "tooltip_data": "Test",
            "base_url": "http://localhost:9999/v1", "api_key": "test-key"
        })).unwrap()).await.unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let invocation = ModelInvocation {
            call_id: "run:0".into(),
            run_id: "run".into(),
            conversation_id: "conversation".into(),
            provider_call_index: 0,
            request: ModelRequest {
                model: ModelSpec::new(model.model_hash),
                prompt: PromptSpec {
                    instructions: "same prefix".into(),
                    tools: vec![],
                },
                history: vec![],
            },
        };
        (
            CacheWarmup::with_idle(store, Arc::new(Recorded(tx)), Duration::from_millis(50)),
            rx,
            invocation,
        )
    }

    fn long_usage() -> Option<Usage> {
        Some(Usage {
            context_input_tokens: Some(60_000),
            cache_read_tokens: Some(55_000),
            ..Usage::default()
        })
    }

    #[tokio::test]
    async fn idle_warmup_is_opt_in_and_replays_the_exact_request_only_once() {
        let (warmup, mut calls, invocation) = fixture().await;
        assert!(!warmup.inner.store.cache_warmup_enabled().await.unwrap());
        warmup.schedule(invocation.clone(), long_usage()).await;
        assert!(warmup.inner.pending.lock().is_empty());
        warmup
            .inner
            .store
            .set_cache_warmup_enabled(true)
            .await
            .unwrap();
        warmup.schedule(invocation.clone(), long_usage()).await;
        assert!(calls.try_recv().is_err());
        let replay = tokio::time::timeout(Duration::from_secs(2), calls.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replay.request, invocation.request);
        assert_eq!(replay.conversation_id, invocation.conversation_id);
        assert_eq!(replay.call_id, "run:0:cache-warmup");
        assert!(
            tokio::time::timeout(Duration::from_millis(120), calls.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn another_turn_or_switching_off_prevents_a_pending_warmup() {
        let (warmup, mut calls, invocation) = fixture().await;
        warmup
            .inner
            .store
            .set_cache_warmup_enabled(true)
            .await
            .unwrap();
        warmup.schedule(invocation.clone(), long_usage()).await;
        warmup.cancel(&invocation.conversation_id);
        assert!(
            tokio::time::timeout(Duration::from_millis(120), calls.recv())
                .await
                .is_err()
        );
        warmup.schedule(invocation, long_usage()).await;
        warmup
            .inner
            .store
            .set_cache_warmup_enabled(false)
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(120), calls.recv())
                .await
                .is_err()
        );
    }

    #[test]
    fn short_or_unmeasured_calls_are_not_replayed() {
        assert!(!cacheable(Usage::default()));
        assert!(!cacheable(Usage {
            context_input_tokens: Some(24_999),
            cache_read_tokens: Some(20_000),
            ..Usage::default()
        }));
        assert!(!cacheable(Usage {
            context_input_tokens: Some(30_000),
            ..Usage::default()
        }));
        assert!(cacheable(Usage {
            context_input_tokens: Some(30_000),
            cache_read_tokens: Some(0),
            ..Usage::default()
        }));
    }
}
