//! Defines retry policy for one logical model call.

use std::time::Duration;

use super::ModelCycleFailure;

/// Attempts after the first one. Rate-limited gateways recover on the order of
/// a minute, so eight attempts over an exponential ladder is the longest wait
/// that still feels like a retry rather than a hang.
pub(super) const MAX_MODEL_RETRIES: u32 = 8;
pub(super) const MODEL_RETRY_BASE_DELAY: Duration = Duration::from_secs(2);
pub(super) const MODEL_RETRY_MAX_DELAY: Duration = Duration::from_secs(60);

/// Delay before the numbered retry (1 is the first retry), or none if no retry is allowed.
///
/// Exponential with jitter, because parallel runs hit the same rate limit at the
/// same moment: a fixed delay keeps them in lockstep and every retry round
/// collides again. Jitter spreads them out without any coordination.
pub(super) fn retry_delay(failure: &ModelCycleFailure, retry_number: u32) -> Option<Duration> {
    if !failure.retryable || !(1..=MAX_MODEL_RETRIES).contains(&retry_number) {
        return None;
    }
    let retries = retry_number - 1;
    let exponential = MODEL_RETRY_BASE_DELAY
        .saturating_mul(1_u32 << retries.min(16))
        .min(MODEL_RETRY_MAX_DELAY);
    let ceiling_ms = exponential.as_millis().min(u128::from(u32::MAX)) as u32;
    let jittered = if ceiling_ms == 0 {
        0
    } else {
        // Half the ceiling fixed, half random: the floor keeps the ladder
        // monotonic, the random half breaks the lockstep.
        let half = ceiling_ms / 2;
        half + pseudo_random(retries, failure) % (ceiling_ms - half + 1)
    };
    Some(Duration::from_millis(u64::from(jittered)))
}

/// Deterministic per-attempt spread; the run id is not available here and a
/// real RNG is not worth a dependency for a retry delay.
fn pseudo_random(retries: u32, failure: &ModelCycleFailure) -> u32 {
    let mut hash = 2_166_136_261_u32 ^ retries;
    for byte in failure.failure.message().bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{
            CanonicalMessage, ConversationId, ErrorTextRedactor, ModelInvocation, ModelSpec,
            Origin, PreparedRun, PromptSpec, Role, RunAction, RunId, RunKind,
        },
        provider::{FinishReason, ModelEvent, Provider, ProviderStream},
        run::{channel, ModelCycleFailure, RunEngine, RunEvent, RunFailure, RunOutcome},
        store::Store,
        Error,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use tokio_util::sync::CancellationToken;

    /// Any replay succeeds, so a spurious second attempt is observable and the test terminates.
    struct RecoveringProvider {
        first: Mutex<Option<Vec<crate::Result<ModelEvent>>>>,
        calls: AtomicUsize,
    }

    impl Provider for RecoveringProvider {
        fn stream(&self, invocation: ModelInvocation, _: CancellationToken) -> ProviderStream {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let reply = self.first.lock().unwrap().take().unwrap_or_else(|| {
                vec![
                    Ok(ModelEvent::Start {
                        model_call_id: invocation.call_id,
                    }),
                    Ok(ModelEvent::TextStart),
                    Ok(ModelEvent::TextDelta("recovered".into())),
                    Ok(ModelEvent::TextEnd),
                    Ok(ModelEvent::Done(FinishReason::Stop)),
                ]
            });
            Box::pin(tokio_stream::iter(reply))
        }
    }

    async fn run_with_first_attempt(
        first: Vec<crate::Result<ModelEvent>>,
    ) -> (usize, RunOutcome, Vec<RunEvent>) {
        let (calls, outcome, events, _store) = run_with_attempt_redactor(first, None).await;
        (calls, outcome, events)
    }

    async fn run_with_attempt_redactor(
        first: Vec<crate::Result<ModelEvent>>,
        error_redactor: Option<ErrorTextRedactor>,
    ) -> (usize, RunOutcome, Vec<RunEvent>, Store) {
        let provider = Arc::new(RecoveringProvider {
            first: Mutex::new(Some(first)),
            calls: AtomicUsize::new(0),
        });
        let store = Store::connect("sqlite::memory:").await.unwrap();
        let conversation_id = ConversationId::new("retry-test");
        let base_checkpoint_id = store
            .import_checkpoint(
                &conversation_id,
                &[CanonicalMessage::text(
                    "user",
                    Role::User,
                    Origin::User,
                    "question",
                )],
            )
            .await
            .unwrap();
        let prepared = PreparedRun {
            run_id: RunId::new("run"),
            cursor_request_id: None,
            conversation_id,
            kind: RunKind::Root,
            model: ModelSpec::new("test"),
            prompt: PromptSpec {
                instructions: String::new(),
                tools: vec![],
            },
            initial_messages: vec![],
            action: RunAction::Start,
            base_checkpoint_id,
        };
        let engine = match error_redactor {
            Some(redactor) => {
                RunEngine::new(store.clone(), provider.clone()).with_error_redactor(redactor)
            }
            None => RunEngine::new(store.clone(), provider.clone()),
        };
        let (port, mut session, handle) = channel(prepared.run_id.clone(), 16);
        let (outcome, events) =
            tokio::join!(engine.run(prepared, port, handle.cancellation()), async {
                let mut observed = Vec::new();
                while let Some(event) = session.events.recv().await {
                    match event {
                        RunEvent::MessagesCommitted(commit) => commit.barrier.complete(Ok(())),
                        RunEvent::ExecuteToolRound { .. } => {
                            panic!("an interrupted tool call must not execute")
                        }
                        other => observed.push(other),
                    }
                }
                observed
            });
        (
            provider.calls.load(Ordering::Relaxed),
            outcome,
            events,
            store,
        )
    }

    fn start() -> crate::Result<ModelEvent> {
        Ok(ModelEvent::Start {
            model_call_id: "first".into(),
        })
    }

    fn text(events: &[RunEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                RunEvent::TextDelta(delta) => Some(delta.as_str()),
                _ => None,
            })
            .collect()
    }

    fn assert_interrupted(calls: usize, outcome: RunOutcome, events: &[RunEvent], cause: &str) {
        assert_eq!(calls, 1, "a published attempt must never be replayed");
        let RunOutcome::Failed(error) = outcome else {
            panic!("expected a mid-stream failure, got {outcome:?}")
        };
        assert!(
            error.message().contains("stream interrupted after output"),
            "{error:?}"
        );
        assert!(error.message().contains(cause), "{error:?}");
        assert!(!events.iter().any(|event| matches!(
            event,
            RunEvent::ModelAttemptFailed { .. } | RunEvent::AutoCompactionStarted
        )));
    }

    #[tokio::test]
    async fn a_503_before_output_retries_and_delivers_the_answer_once() {
        let (calls, outcome, events) =
            run_with_first_attempt(vec![Err(Error::Provider("HTTP 503: unavailable".into()))])
                .await;
        assert_eq!(calls, 2);
        assert_eq!(outcome, RunOutcome::Completed);
        assert_eq!(text(&events), "recovered");
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, RunEvent::ModelAttemptFailed { attempt: 1, .. }))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_disconnect_after_text_keeps_the_delivered_delta_without_retrying() {
        let (calls, outcome, events) = run_with_first_attempt(vec![
            start(),
            Ok(ModelEvent::TextStart),
            Ok(ModelEvent::TextDelta("partial".into())),
            Err(Error::Provider("connection reset".into())),
        ])
        .await;
        assert_interrupted(calls, outcome, &events, "connection reset");
        assert_eq!(text(&events), "partial");
    }

    #[tokio::test]
    async fn a_disconnect_after_tool_start_never_replays_or_executes_the_call() {
        let (calls, outcome, events) = run_with_first_attempt(vec![
            start(),
            Ok(ModelEvent::ToolCallStart {
                index: 0,
                call_id: "tool-1".into(),
                name: "Shell".into(),
            }),
            Err(Error::Provider("connection reset".into())),
        ])
        .await;
        assert_interrupted(calls, outcome, &events, "connection reset");
        assert_eq!(events.iter().filter(|event| matches!(event, RunEvent::ToolCallStart {call_id, ..} if call_id == "tool-1")).count(), 1);
    }

    #[tokio::test]
    async fn eof_after_thinking_is_terminal_even_without_answer_text() {
        let (calls, outcome, events) = run_with_first_attempt(vec![
            start(),
            Ok(ModelEvent::ThinkingStart),
            Ok(ModelEvent::ThinkingDelta("partial thought".into())),
            Ok(ModelEvent::ThinkingEnd),
        ])
        .await;
        assert_interrupted(calls, outcome, &events, "EOF before Done");
        assert!(events.iter().any(
            |event| matches!(event, RunEvent::ThinkingDelta(delta) if delta == "partial thought")
        ));
    }

    #[tokio::test]
    async fn an_overflow_after_output_cannot_replay_via_compaction() {
        let (calls, outcome, events) = run_with_first_attempt(vec![
            start(),
            Ok(ModelEvent::TextStart),
            Ok(ModelEvent::TextDelta("partial".into())),
            Err(Error::Provider("HTTP 400: context_length_exceeded".into())),
        ])
        .await;
        assert_interrupted(calls, outcome, &events, "context_length_exceeded");
    }

    #[tokio::test]
    async fn a_redacted_failure_after_output_is_not_replayed_and_resets_policy() {
        let (calls, outcome, events) = run_with_first_attempt(vec![
            start(),
            Ok(ModelEvent::TextStart),
            Ok(ModelEvent::TextDelta("partial".into())),
            Err(Error::ProviderRedacted {
                message: "[redacted]".into(),
                retryable: true,
                retry_with_compaction: true,
            }),
        ])
        .await;
        assert_interrupted(
            calls,
            outcome.clone(),
            &events,
            "model stream interrupted after output; request was not replayed: [redacted]",
        );
        let RunOutcome::Failed(RunFailure::ProviderRedacted {
            message,
            retryable,
            retry_with_compaction,
        }) = outcome
        else {
            panic!("expected redacted interruption, got {outcome:?}");
        };
        assert_eq!(
            message,
            "model stream interrupted after output; request was not replayed: [redacted]"
        );
        assert!(!retryable);
        assert!(!retry_with_compaction);
    }

    fn failure(retryable: bool) -> ModelCycleFailure {
        ModelCycleFailure {
            failure: RunFailure::Provider("failed".into()),
            partial_text: String::new(),
            partial_reasoning: String::new(),
            usage: None,
            retry_with_compaction: false,
            retryable,
        }
    }

    #[test]
    fn permits_eight_retries_after_the_initial_attempt() {
        let retryable = failure(true);
        assert_eq!(retry_delay(&retryable, 0), None);
        for number in 1..=MAX_MODEL_RETRIES {
            assert!(retry_delay(&retryable, number).is_some());
        }
        assert_eq!(retry_delay(&retryable, MAX_MODEL_RETRIES + 1), None);
    }

    #[test]
    fn terminal_failures_never_retry() {
        assert_eq!(retry_delay(&failure(false), 1), None);
    }

    #[test]
    fn retry_number_one_uses_the_base_backoff_window() {
        let first_delay = retry_delay(&failure(true), 1).unwrap();
        assert!(
            (MODEL_RETRY_BASE_DELAY / 2..=MODEL_RETRY_BASE_DELAY).contains(&first_delay),
            "first retry delay {first_delay:?} is outside the base window"
        );
    }

    #[test]
    fn the_backoff_window_doubles_until_the_ceiling() {
        let failed = failure(true);
        for (number, seconds) in (1..).zip([2, 4, 8, 16, 32, 60, 60, 60]) {
            let delay = retry_delay(&failed, number).unwrap();
            let ceiling = Duration::from_secs(seconds);
            assert!(
                (ceiling / 2..=ceiling).contains(&delay),
                "retry {number}: {delay:?}"
            );
        }
    }

    #[test]
    fn parallel_failures_do_not_share_one_delay() {
        let first = ModelCycleFailure {
            failure: RunFailure::Provider("OpenAI Chat 429 Too Many Requests".into()),
            partial_text: String::new(),
            partial_reasoning: String::new(),
            usage: None,
            retry_with_compaction: false,
            retryable: true,
        };
        let second = ModelCycleFailure {
            failure: RunFailure::Provider("Anthropic 529 Overloaded".into()),
            partial_text: String::new(),
            partial_reasoning: String::new(),
            usage: None,
            retry_with_compaction: false,
            retryable: true,
        };
        assert_ne!(retry_delay(&first, 3), retry_delay(&second, 3));
    }

    #[tokio::test]
    async fn terminal_failure_redacts_events_and_persisted_errors() {
        let redactor = ErrorTextRedactor::from_values([
            "fixture-api-key".to_owned(),
            "fixture-custom-header".to_owned(),
        ]);
        let first = vec![
            start(),
            Err(Error::ProviderRefusal(
                "upstream rejected fixture-api-key with header fixture-custom-header at https://api.example.test/v1?signature=fixture-query-secret".into(),
            )),
        ];
        let (calls, outcome, events, store) =
            run_with_attempt_redactor(first, Some(redactor)).await;
        assert_eq!(calls, 1);
        let RunOutcome::Failed(RunFailure::ProviderRefusal(message)) = &outcome else {
            panic!("expected terminal refusal, got {outcome:?}");
        };
        let event_debug = format!("{events:?}");
        let stored_run: Option<String> = sqlx::query_scalar("SELECT failure_summary FROM runs")
            .fetch_one(store.pool())
            .await
            .unwrap();
        for secret in [
            "fixture-api-key",
            "fixture-custom-header",
            "fixture-query-secret",
        ] {
            assert!(!message.contains(secret), "{message}");
            assert!(!event_debug.contains(secret), "{event_debug}");
            assert!(
                !stored_run.as_deref().unwrap_or_default().contains(secret),
                "{stored_run:?}"
            );
        }
        assert!(message.contains("[redacted]"), "{message}");
        assert_eq!(stored_run.as_deref(), Some(message.as_str()));
    }
}
