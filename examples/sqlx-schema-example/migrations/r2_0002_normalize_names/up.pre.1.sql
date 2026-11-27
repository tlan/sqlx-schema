-- Old values of every row the code changes, so abort can restore them.
CREATE TABLE migration_undo_r2_0002 (
    rid        uuid PRIMARY KEY,
    first_name text NOT NULL,
    last_name  text NOT NULL
);
