-- Runs after the abort code restored all rows from the undo table. Each pre
-- file commits on its own, so the abort may find only the first one done.
DROP TABLE migration_undo_r2_0002;
ALTER TABLE person DROP COLUMN IF EXISTS display_name;
