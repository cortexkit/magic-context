-- Fixture setup only: the tests exercise rollback on a store already at 114.
-- Empty tables from newer migrations are safe to remove from a test fixture.
DROP TRIGGER memories_keeper_purge;
DROP TABLE keeper_list_item_memories;
DROP TABLE keeper_list_items;
DROP TABLE keeper_daily_lists;
DROP TABLE keeper_daily_slots;
DROP TABLE keeper_daily_slot_counts;
DROP TABLE keeper_proposals;
DROP TABLE keeper_receipts;
DROP TABLE keeper_verdicts;
DROP TABLE keeper_session_memories;
DROP TABLE keeper_sessions;
DROP TABLE keeper_passes;
DROP TABLE keeper_memory_state;
DELETE FROM schema_migrations WHERE version = 116;
DROP TABLE mc_import_origins;
DROP TABLE mc_import_records;
DROP TABLE mc_import_replies;
DELETE FROM schema_migrations WHERE version = 115;
