-- The code only fills the new columns, so dropping them restores the old state.
ALTER TABLE person DROP COLUMN first_name, DROP COLUMN last_name;
