-- Point of no return: the old column is dropped.
ALTER TABLE person
    ALTER COLUMN first_name SET NOT NULL,
    ALTER COLUMN last_name  SET NOT NULL,
    DROP COLUMN full_name;
