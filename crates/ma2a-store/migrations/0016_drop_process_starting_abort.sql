INSERT INTO schema_migrations(version, name) VALUES (16, 'drop_process_starting_abort');

ALTER TABLE processes DROP COLUMN starting_abort;
