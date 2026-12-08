-- Fixture setup only: the tests exercise rollback on a store already at 114.
-- Empty tables from the newer migration are safe to remove from a test fixture.
DROP TABLE mc_import_origins;
DROP TABLE mc_import_records;
DROP TABLE mc_import_replies;
DELETE FROM schema_migrations WHERE version = 115;
