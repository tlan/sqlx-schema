-- Schema downgrade only: the normalized casing stays.
ALTER TABLE person DROP COLUMN display_name;
