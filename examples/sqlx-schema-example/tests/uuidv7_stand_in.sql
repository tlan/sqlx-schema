-- Stand-in for PostgreSQL 18's uuidv7() on older servers, for tests and for
-- `verify --scratch-setup tests/uuidv7_stand_in.sql`. Never use it in
-- production: the framework requires PostgreSQL 18.
--
-- Time-ordered; a sequence keeps it monotonic, which the event log ordering
-- relies on (as it does on the real uuidv7()).
CREATE SEQUENCE IF NOT EXISTS uuidv7_stand_in_sequence;
CREATE OR REPLACE FUNCTION uuidv7() RETURNS uuid LANGUAGE sql AS $$
    SELECT (lpad(to_hex((extract(epoch FROM clock_timestamp()) * 1000)::bigint), 12, '0')
            || lpad(to_hex(nextval('uuidv7_stand_in_sequence')), 20, '0'))::uuid
$$;
