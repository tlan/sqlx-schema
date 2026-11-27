ALTER TABLE person
    ALTER COLUMN full_name SET NOT NULL,
    DROP COLUMN first_name,
    DROP COLUMN last_name;
