-- Snapshots each provider call's agent identity so lineage pruning can drop
-- historical runs without losing the call's agent classification.
ALTER TABLE llm_calls ADD COLUMN run_kind TEXT;
ALTER TABLE llm_calls ADD COLUMN subagent_kind TEXT;

UPDATE llm_calls
SET run_kind = (SELECT r.run_kind FROM runs r WHERE r.run_id = llm_calls.run_id),
    subagent_kind = (SELECT r.subagent_kind FROM runs r WHERE r.run_id = llm_calls.run_id)
WHERE EXISTS (SELECT 1 FROM runs r WHERE r.run_id = llm_calls.run_id);
