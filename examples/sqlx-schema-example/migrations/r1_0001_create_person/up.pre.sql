CREATE TABLE person (
    rid       uuid PRIMARY KEY DEFAULT uuidv7(),
    full_name text NOT NULL
);

-- Rows of this table are sealed: seal = SHA-256(key, rid, xmin, body).
-- Any migration that writes new row versions here must re-seal them.
CREATE TABLE document (
    rid        uuid PRIMARY KEY DEFAULT uuidv7(),
    person_rid uuid NOT NULL REFERENCES person (rid),
    body       text NOT NULL,
    seal       bytea NOT NULL
);
