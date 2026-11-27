-- Runs after the abort code restored all rows from the undo table.
DROP TABLE migration_undo_r2_0002;
ALTER TABLE person DROP COLUMN display_name;
