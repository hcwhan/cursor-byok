-- Call diagnostics count and group tools by their originating model call.
CREATE INDEX IF NOT EXISTS idx_tool_round_calls_model_call_id ON tool_round_calls(model_call_id);

-- Conversation exports seek Cursor traces by conversation in addition to run linkage.
CREATE INDEX IF NOT EXISTS idx_cursor_run_traces_conversation_id ON cursor_run_traces(conversation_id);

-- Snapshot polling counts live work without visiting finished history.
CREATE INDEX IF NOT EXISTS idx_llm_calls_running ON llm_calls(call_id) WHERE status = 'running';
CREATE INDEX IF NOT EXISTS idx_runs_running ON runs(run_id) WHERE status = 'running';
