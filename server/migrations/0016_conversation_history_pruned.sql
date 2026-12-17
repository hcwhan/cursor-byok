-- Records pruning that removed a Conversation's checkpoint history and rebuilt an empty root.
ALTER TABLE conversations ADD COLUMN history_pruned_at_ms INTEGER;
