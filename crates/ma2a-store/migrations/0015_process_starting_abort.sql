INSERT INTO schema_migrations(version, name) VALUES (15, 'process_starting_abort');

ALTER TABLE processes
    ADD COLUMN starting_abort INTEGER CHECK (starting_abort IS NULL OR starting_abort IN (0, 1));
