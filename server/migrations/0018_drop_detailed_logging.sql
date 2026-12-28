-- retire-ok llm_call_requests llm_call_response_chunks cursor_run_traces cursor_run_trace_artifacts
-- Delete recorded request/response bodies and Cursor trace structures. Wire blobs stay
-- under the existing grace-period cache cleanup: root-message blobs have no edges and
-- cannot be distinguished from trace-only references once artifacts are removed.
-- Retired fault-drill history is identified by its original error prefixes, so remove
-- those synthetic terminal calls before error redaction; startup cleanup cannot match
-- them after their messages become [redacted].
DELETE FROM llm_calls
WHERE status = 'error'
  AND (
    (error_kind = 'provider'
      AND substr(error_message, 1, length('provider error: provider fault drill HTTP '))
        = 'provider error: provider fault drill HTTP ')
    OR
    (error_kind = 'internal'
      AND substr(error_message, 1, length('protocol error: provider fault drill: '))
        = 'protocol error: provider fault drill: ')
  );

UPDATE llm_calls
SET error_message = '[redacted]'
WHERE error_message IS NOT NULL;

UPDATE runs
SET failure_summary = '[redacted]'
WHERE failure_summary IS NOT NULL;

UPDATE cursor_official_calls
SET error_message = '[redacted]'
WHERE error_message IS NOT NULL;

DROP TABLE llm_call_requests;
DROP TABLE llm_call_response_chunks;
DROP TABLE cursor_run_trace_artifacts;
DROP TABLE cursor_run_traces;

ALTER TABLE llm_calls DROP COLUMN detailed;

DELETE FROM service_settings WHERE setting_key = 'llm_detailed_logging';
