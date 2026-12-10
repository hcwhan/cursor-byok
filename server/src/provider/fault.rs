//! Injects opt-in, process-local failures into the managed provider stream.
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use async_stream::try_stream;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{Error, Result};

use super::{CallRecorder, ModelEvent, ProviderStream};

const MAX_DELAY_MS: u64 = 60_000;
const MAX_MESSAGE_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FaultMode {
    Error,
    Timeout,
    Stall,
    Garbage,
}

#[derive(Deserialize)]
pub(crate) struct FaultInput {
    pub(crate) model_hash: String,
    pub(crate) mode: FaultMode,
    pub(crate) status_code: Option<u16>,
    #[serde(default)]
    pub(crate) after_ms: u64,
    pub(crate) message: Option<String>,
}

impl FaultInput {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.model_hash.trim() != self.model_hash
            || self.model_hash.is_empty()
            || self.model_hash.len() > 512
            || self.model_hash.chars().any(char::is_control)
        {
            return Err(Error::Config(
                "fault drill requires a valid model hash".into(),
            ));
        }
        if self
            .status_code
            .is_some_and(|status| !(400..=599).contains(&status))
        {
            return Err(Error::Config(
                "fault drill status_code must be between 400 and 599".into(),
            ));
        }
        if self.after_ms > MAX_DELAY_MS {
            return Err(Error::Config(
                "fault drill after_ms must not exceed 60000".into(),
            ));
        }
        if self
            .message
            .as_ref()
            .is_some_and(|message| message.len() > MAX_MESSAGE_BYTES)
        {
            return Err(Error::Config(
                "fault drill message must not exceed 1024 bytes".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Serialize)]
pub(crate) struct FaultView {
    pub(crate) model_hash: String,
    pub(crate) mode: FaultMode,
    status_code: u16,
    after_ms: u64,
    message: Option<String>,
    hit_count: u64,
}

pub(super) struct FaultRule {
    configuration: FaultView,
    hits: Arc<AtomicU64>,
}

#[derive(Clone, Default)]
pub struct FaultRegistry {
    rules: Arc<RwLock<BTreeMap<String, Arc<FaultRule>>>>,
}

impl FaultRegistry {
    pub(crate) fn replace(&self, input: FaultInput) -> Vec<FaultView> {
        let mut rules = self.rules.write();
        // Live streams keep their current behavior. Edits keep the count; a
        // removed rule starts at zero if it is added again.
        let hits = rules
            .get(&input.model_hash)
            .map(|previous| previous.hits.clone())
            .unwrap_or_default();
        rules.insert(
            input.model_hash.clone(),
            Arc::new(FaultRule {
                configuration: FaultView {
                    model_hash: input.model_hash,
                    mode: input.mode,
                    status_code: input.status_code.unwrap_or(503),
                    after_ms: input.after_ms,
                    message: input.message,
                    hit_count: 0,
                },
                hits,
            }),
        );
        Self::views(&rules)
    }

    pub(crate) fn list(&self) -> Vec<FaultView> {
        Self::views(&self.rules.read())
    }

    pub(crate) fn remove(&self, model_hash: &str) -> Vec<FaultView> {
        let mut rules = self.rules.write();
        rules.remove(model_hash);
        Self::views(&rules)
    }

    pub(crate) fn clear(&self) {
        self.rules.write().clear();
    }

    pub(super) fn lookup(&self, model_hash: &str) -> Option<Arc<FaultRule>> {
        self.rules.read().get(model_hash).cloned()
    }

    fn views(rules: &BTreeMap<String, Arc<FaultRule>>) -> Vec<FaultView> {
        rules
            .values()
            .map(|rule| {
                let mut view = rule.configuration.clone();
                view.hit_count = rule.hits.load(Ordering::Relaxed);
                view
            })
            .collect()
    }
}

impl FaultRule {
    pub(super) fn mode(&self) -> FaultMode {
        self.configuration.mode
    }

    /// Claims the drill after resolving the model and before constructing any
    /// upstream client. Synthetic errors, timeouts and malformed streams never
    /// open an upstream connection.
    pub(super) fn substitute(
        &self,
        recorder: &CallRecorder,
        call_id: &str,
        cancellation: &CancellationToken,
    ) -> Option<ProviderStream> {
        self.hits.fetch_add(1, Ordering::Relaxed);
        if self.mode() == FaultMode::Stall {
            return None;
        }
        let rule = self.configuration.clone();
        let recorder = recorder.clone();
        let call_id = call_id.to_owned();
        let cancellation = cancellation.clone();
        Some(Box::pin(try_stream! {
            if cancellation.is_cancelled() {
                return;
            }
            match rule.mode {
                FaultMode::Error => {
                    recorder.response_headers(rule.status_code).await?;
                    let message = rule.message.as_deref().unwrap_or("synthetic upstream error");
                    Err(Error::Provider(format!("provider fault drill HTTP {}: {message}", rule.status_code)))?;
                }
                FaultMode::Timeout => cancellation.cancelled().await,
                FaultMode::Garbage => {
                    recorder.response_headers(200).await?;
                    yield ModelEvent::Start { model_call_id: call_id };
                    yield ModelEvent::TextStart;
                    yield ModelEvent::TextDelta("Synthetic partial response".into());
                    if wait_or_cancel(rule.after_ms, &cancellation).await {
                        recorder.response_chunk(b"data: [synthetic invalid event]\n\n").await?;
                        let message = rule.message.as_deref().unwrap_or("malformed synthetic provider event");
                        Err(Error::Protocol(format!("provider fault drill: {message}")))?;
                    }
                }
                FaultMode::Stall => unreachable!("stall wraps the real provider"),
            }
        }))
    }

    pub(super) async fn before_event(&self, cancellation: &CancellationToken) -> bool {
        if self.mode() != FaultMode::Stall {
            return !cancellation.is_cancelled();
        }
        // Artificial delivery delay is separate from the upstream idle timer.
        wait_or_cancel(self.configuration.after_ms, cancellation).await
    }
}

async fn wait_or_cancel(delay_ms: u64, cancellation: &CancellationToken) -> bool {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => false,
        () = tokio::time::sleep(Duration::from_millis(delay_ms)) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stall_delays_each_event_and_cancellation_releases_a_stalled_stream() {
        let registry = FaultRegistry::default();
        registry.replace(FaultInput {
            model_hash: "fixture".into(),
            mode: FaultMode::Stall,
            status_code: None,
            after_ms: 100,
            message: None,
        });
        let rule = registry.lookup("fixture").unwrap();
        let cancellation = CancellationToken::new();
        for _ in 0..2 {
            let started = std::time::Instant::now();
            assert!(rule.before_event(&cancellation).await);
            assert!(started.elapsed() >= Duration::from_millis(100));
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(5), rule.before_event(&cancellation))
                .await
                .is_err()
        );
        cancellation.cancel();
        assert!(!rule.before_event(&cancellation).await);
    }
}
