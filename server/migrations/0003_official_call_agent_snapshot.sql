-- Records the agent identity observed on each Cursor upstream request.
ALTER TABLE cursor_official_calls ADD COLUMN run_kind TEXT;
ALTER TABLE cursor_official_calls ADD COLUMN subagent_kind TEXT;
