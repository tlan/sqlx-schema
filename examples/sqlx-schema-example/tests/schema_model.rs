//! The schema model: reading a database's schema, rendering it as SQL that
//! builds the same schema, and writing it to files.

mod support;

use sqlx_schema::schema::{
    DatabaseSchema, ReplicaIdentity, SchemaDiff, SchemaDiffOptions, SchemaFormat, TriggerFiring,
};
use sqlx_schema::sqlx::{self, AssertSqlSafe, Connection};
use support::{TestDatabase, TestServer};

/// A schema using most of what the model covers: schemas (one empty, one
/// needing quotes), enums, domains, composite types, sequences, functions
/// (one in SQL using a table created after it, a trigger function, a
/// procedure, one of a table's row type that its index and policy use),
/// identity, serial, generated and collated columns, every
/// constraint kind, partial and partitioned indexes, an unlogged and a
/// partitioned table, triggers, row-level security, policies, views on
/// views, and a materialized view with an index.
const RICH_SCHEMA: &str = r#"
CREATE SCHEMA app;
CREATE SCHEMA "Empty Schema";
CREATE TYPE app.mood AS ENUM ('sad', 'ok', 'it''s fine');
CREATE DOMAIN app.positive AS integer NOT NULL DEFAULT 1 CONSTRAINT positive_check CHECK (VALUE > 0);
CREATE TYPE app.address AS (street text, zip character varying(10) COLLATE "C");
CREATE SEQUENCE app.counter AS integer START WITH 100 INCREMENT BY 5 CACHE 10;
CREATE FUNCTION app.double(value integer) RETURNS integer LANGUAGE sql IMMUTABLE AS 'SELECT value * 2';
-- Created with another search path: its default must still name the function's schema.
SET search_path TO app;
CREATE DOMAIN app.doubled_one AS integer DEFAULT double(1);
RESET search_path;
CREATE FUNCTION app.touch() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN NEW.updated := now(); RETURN NEW; END$$;
CREATE TABLE app.person (
    id bigint GENERATED ALWAYS AS IDENTITY (START WITH 10),
    name text COLLATE "C" NOT NULL,
    "Nick Name" character varying(40) DEFAULT 'x',
    mood app.mood DEFAULT 'ok',
    score app.positive,
    doubled integer GENERATED ALWAYS AS (app.double(2)) STORED,
    home app.address,
    serial_no serial,
    ticket integer DEFAULT nextval('app.counter'),
    updated timestamptz,
    CONSTRAINT person_pkey PRIMARY KEY (id),
    CONSTRAINT person_name_key UNIQUE (name),
    CONSTRAINT name_not_empty CHECK (length(name) > 0)
) WITH (fillfactor = 80);
CREATE FUNCTION app.count_people() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM app.person';
CREATE TABLE app."order" (
    id bigserial PRIMARY KEY,
    person_id bigint NOT NULL REFERENCES app.person (id) ON DELETE CASCADE,
    placed date NOT NULL
);
CREATE INDEX order_person ON app."order" (person_id) WHERE placed > '2020-01-01';
CREATE UNIQUE INDEX order_id_placed ON app."order" (id, placed);
ALTER TABLE app."order" REPLICA IDENTITY USING INDEX order_id_placed;
CREATE UNLOGGED TABLE app.cache (key text PRIMARY KEY, value jsonb);
-- Forced for when it is enabled, which it is not yet.
ALTER TABLE app.cache FORCE ROW LEVEL SECURITY;
ALTER TABLE app.cache REPLICA IDENTITY FULL;
CREATE TABLE app.event (id bigint NOT NULL, happened date NOT NULL, PRIMARY KEY (id, happened)) PARTITION BY RANGE (happened);
CREATE TABLE app.event_2026 PARTITION OF app.event FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
ALTER TABLE app.event_2026 REPLICA IDENTITY NOTHING;
CREATE INDEX event_happened ON app.event (happened);
-- A partitioned table named like a keyword of newer servers only (printed
-- unquoted by 13-16), with an index whose name holds the clause naming it.
CREATE TABLE app.merge_action (k integer) PARTITION BY LIST (k);
CREATE TABLE app.merge_action_1 PARTITION OF app.merge_action FOR VALUES IN (1);
CREATE INDEX "x ON ONLY app.merge_action y" ON app.merge_action (k);
CREATE INDEX "x ON ONLY app.event y" ON app.event (id);
CREATE TRIGGER person_touch BEFORE UPDATE ON app.person FOR EACH ROW EXECUTE FUNCTION app.touch();
CREATE TRIGGER person_touch_disabled BEFORE UPDATE ON app.person FOR EACH ROW EXECUTE FUNCTION app.touch();
ALTER TABLE app.person DISABLE TRIGGER person_touch_disabled;
CREATE TRIGGER person_touch_replica BEFORE UPDATE ON app.person FOR EACH ROW EXECUTE FUNCTION app.touch();
ALTER TABLE app.person ENABLE REPLICA TRIGGER person_touch_replica;
CREATE TRIGGER person_touch_always BEFORE UPDATE ON app.person FOR EACH ROW EXECUTE FUNCTION app.touch();
ALTER TABLE app.person ENABLE ALWAYS TRIGGER person_touch_always;
ALTER TABLE app.person ENABLE ROW LEVEL SECURITY;
ALTER TABLE app.person FORCE ROW LEVEL SECURITY;
ALTER TABLE app.person REPLICA IDENTITY USING INDEX person_name_key;
CREATE POLICY only_happy ON app.person AS RESTRICTIVE FOR SELECT TO PUBLIC USING (mood <> 'sad');
-- A function of the table's row type, used by its index and policy (created after every table).
CREATE FUNCTION app.has_name(person app.person) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT person.name <> ''''';
CREATE INDEX person_has_name ON app.person (app.has_name(person));
CREATE POLICY named ON app.person FOR UPDATE USING (app.has_name(person));
CREATE VIEW app.happy_people WITH (security_barrier = true) AS SELECT id, name FROM app.person WHERE mood = 'ok';
CREATE VIEW app.happy_names AS SELECT name FROM app.happy_people;
CREATE MATERIALIZED VIEW app.order_counts AS SELECT person_id, count(*) AS orders FROM app."order" GROUP BY person_id;
CREATE UNIQUE INDEX order_counts_person ON app.order_counts (person_id);
-- A materialized view whose query reads a view created after it, through a
-- function whose body leaves no dependency; and one never filled.
CREATE VIEW app.zz_people AS SELECT id FROM app.person;
CREATE FUNCTION app.count_zz_people() RETURNS bigint LANGUAGE sql STABLE AS 'SELECT count(*) FROM app.zz_people';
CREATE MATERIALIZED VIEW app.a_people_count AS SELECT app.count_zz_people() AS people;
CREATE MATERIALIZED VIEW app.unfilled AS SELECT id FROM app.person WITH NO DATA;
CREATE MATERIALIZED VIEW app.person_names WITH (fillfactor = 90, toast.autovacuum_enabled = false) AS SELECT name FROM app.person;
ALTER TABLE app.person_names REPLICA IDENTITY FULL;
CREATE PROCEDURE app.reset() LANGUAGE sql AS 'DELETE FROM app.cache';
"#;

async fn execute(database: &TestDatabase, sql: &str) {
    let mut connection = database.connect().await;
    let mut transaction = connection.begin().await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).execute(&mut *transaction).await.unwrap();
    transaction.commit().await.unwrap();
    database.close(connection).await;
}

async fn capture(database: &TestDatabase) -> DatabaseSchema {
    let mut connection = database.connect().await;
    let schema = DatabaseSchema::capture(&mut connection).await.unwrap();
    database.close(connection).await;
    schema
}

/// SQL rendered from a schema (without what an empty database already has)
/// builds the same schema on an empty database, and the JSON and YAML files
/// read back as the same schema.
#[tokio::test]
async fn rendered_sql_builds_the_same_schema_and_files_read_back_the_same() {
    let server = TestServer::start().await;
    let source = server.create_database("schema_model_source").await;
    let copy = server.create_database("schema_model_copy").await;
    execute(&source, RICH_SCHEMA).await;
    let schema = capture(&source).await;
    // What every new database has (on servers older than 18 the tests'
    // template provides a stand-in `uuidv7()`).
    let empty = capture(&copy).await;

    assert!(schema.schemas.contains(&"Empty Schema".to_owned()));
    let person = schema.table(&sqlx_schema::schema::QualifiedName::new("app", "person")).unwrap();
    assert!(person.columns.iter().any(|column| column.identity.is_some()));
    assert!(person.depends_on.iter().any(|dependency| dependency == "enum app.mood"), "{:?}", person.depends_on);
    let firing = |name: &str| person.triggers.iter().find(|trigger| trigger.name == name).unwrap().firing;
    assert_eq!(firing("person_touch"), None);
    assert_eq!(firing("person_touch_disabled"), Some(TriggerFiring::Disabled));
    assert_eq!(firing("person_touch_replica"), Some(TriggerFiring::Replica));
    assert_eq!(firing("person_touch_always"), Some(TriggerFiring::Always));
    assert!(schema.unsupported.is_empty(), "{:?}", schema.unsupported);
    let populated = |name: &str| schema.views.iter().find(|view| view.name.name == name).unwrap().populated;
    assert!(populated("a_people_count") && populated("zz_people") && !populated("unfilled"));
    let names = schema.views.iter().find(|view| view.name.name == "person_names").unwrap();
    assert_eq!(names.options, ["fillfactor=90", "toast.autovacuum_enabled=false"]);
    assert_eq!(names.replica_identity, Some(ReplicaIdentity::Full));
    let replica_identity = |name: &str| {
        schema.table(&sqlx_schema::schema::QualifiedName::new("app", name)).unwrap().replica_identity.clone()
    };
    assert_eq!(replica_identity("cache"), Some(ReplicaIdentity::Full));
    assert_eq!(replica_identity("event_2026"), Some(ReplicaIdentity::Nothing));
    assert_eq!(replica_identity("person"), Some(ReplicaIdentity::Index { name: "person_name_key".to_owned() }));
    assert_eq!(replica_identity("order"), Some(ReplicaIdentity::Index { name: "order_id_placed".to_owned() }));
    assert_eq!(replica_identity("event"), None);
    let cache = schema.table(&sqlx_schema::schema::QualifiedName::new("app", "cache")).unwrap();
    assert!(cache.row_security.is_some_and(|security| security.forced && !security.enabled), "{cache:?}");

    let rendered = schema.without(&empty).render_sql().unwrap();
    assert!(rendered.not_rendered.is_empty());
    execute(&copy, &rendered.sql).await;
    let rebuilt = capture(&copy).await;
    let comparison = schema.compare(&rebuilt);
    assert!(comparison.is_identical(), "{}\n\n{}", comparison.summary(20), rendered.sql);
    assert!(comparison.column_order_warnings.is_empty(), "{:?}", comparison.column_order_warnings);
    // Not compared (data), but rendering reproduces which views hold rows.
    let filled = |schema: &DatabaseSchema| -> Vec<(String, bool)> {
        schema.views.iter().map(|view| (view.name.to_string(), view.populated)).collect()
    };
    assert_eq!(filled(&rebuilt), filled(&schema));
    assert_eq!(rebuilt.without(&empty).render_sql().unwrap().sql, rendered.sql);

    for format in [SchemaFormat::Json, SchemaFormat::Yaml] {
        let text = schema.to_text(format).unwrap();
        assert_eq!(DatabaseSchema::from_text(format, &text).unwrap(), schema, "{format}");
        assert_eq!(rebuilt.to_text(format).unwrap(), text, "{format} files of the same schema are the same");
    }
    assert!(DatabaseSchema::from_text(SchemaFormat::Sql, &rendered.sql).is_err());
}

/// What the model cannot describe is listed, compared by name and never
/// rendered; objects of extensions and the state tables are left out.
#[tokio::test]
async fn unsupported_objects_are_listed_and_state_tables_left_out() {
    let database = TestDatabase::create("schema_model_unsupported").await;
    execute(
        &database,
        "CREATE TABLE cache (key text PRIMARY KEY);
         CREATE RULE protect AS ON DELETE TO cache DO INSTEAD NOTHING;
         CREATE TABLE parent (id int, name text); CREATE TABLE child () INHERITS (parent);
         CREATE STATISTICS parent_stats ON id, name FROM parent;
         CREATE TABLE ident (k int NOT NULL); CREATE UNIQUE INDEX ident_k ON ident (k);
         ALTER TABLE ident REPLICA IDENTITY USING INDEX ident_k; DROP INDEX ident_k;",
    )
    .await;
    database.runner().upgrade().await.unwrap();
    let schema = capture(&database).await;
    let unsupported: Vec<String> = schema.unsupported.iter().map(ToString::to_string).collect();
    assert!(unsupported.contains(&"rule public.cache.protect".to_owned()), "{unsupported:?}");
    assert!(unsupported.contains(&"table inheritance public.child".to_owned()), "{unsupported:?}");
    assert!(unsupported.contains(&"statistics public.parent_stats".to_owned()), "{unsupported:?}");
    assert!(unsupported.contains(&"replica identity public.ident".to_owned()), "{unsupported:?}");
    assert!(schema.render_sql().unwrap().not_rendered.contains(&"rule public.cache.protect".to_owned()));
    assert!(!schema.render_sql().unwrap().sql.contains("protect"));
    assert!(schema.tables.iter().all(|table| table.name.name != "migration_state"));
    assert!(schema.objects().keys().all(|key| !key.contains("migration_event_log")));
}

/// A trigger disabled on a partitioned table builds the same; one disabled
/// on a partition alone cannot be rendered (its copy of the parent's
/// trigger is not in the model) and is listed.
#[tokio::test]
async fn triggers_of_partitioned_tables_fire_as_in_the_source_or_are_listed() {
    let server = TestServer::start().await;
    let source = server.create_database("schema_model_partition_trigger_source").await;
    let copy = server.create_database("schema_model_partition_trigger_copy").await;
    execute(
        &source,
        "CREATE FUNCTION public.noop() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
         CREATE TABLE public.event (happened date NOT NULL) PARTITION BY RANGE (happened);
         CREATE TABLE public.event_2026 PARTITION OF public.event FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
         CREATE TRIGGER event_noop BEFORE INSERT ON public.event FOR EACH ROW EXECUTE FUNCTION public.noop();
         ALTER TABLE public.event DISABLE TRIGGER event_noop;",
    )
    .await;
    let schema = capture(&source).await;
    let empty = capture(&copy).await;
    execute(&copy, &schema.without(&empty).render_sql().unwrap().sql).await;
    let comparison = schema.compare(&capture(&copy).await);
    assert!(comparison.is_identical(), "{}", comparison.summary(20));

    execute(&source, "ALTER TABLE public.event_2026 ENABLE ALWAYS TRIGGER event_noop;").await;
    let unsupported: Vec<String> = capture(&source).await.unsupported.iter().map(ToString::to_string).collect();
    assert!(
        unsupported.contains(&"partition trigger setting public.event_2026.event_noop".to_owned()),
        "{unsupported:?}"
    );
}

/// A `BEGIN ATOMIC` function (PostgreSQL 14+) reading a table, used by that
/// table's column default and check constraint, or by a check of a domain
/// the table uses, makes a dependency cycle: the table (or domain) is
/// created without those parts, which are added once the function exists.
#[tokio::test]
async fn cycles_through_atomic_function_bodies_are_broken_by_adding_parts_later() {
    let server = TestServer::start().await;
    if server.major_version().await < 14 {
        return;
    }
    let source = server.create_database("schema_model_cycle_source").await;
    let copy = server.create_database("schema_model_cycle_copy").await;
    execute(
        &source,
        "CREATE SCHEMA cycle;
         CREATE TABLE cycle.counted (id int);
         CREATE FUNCTION cycle.counted_rows() RETURNS bigint LANGUAGE sql BEGIN ATOMIC SELECT count(*) FROM cycle.counted; END;
         ALTER TABLE cycle.counted ADD COLUMN number bigint DEFAULT cycle.counted_rows(),
             ADD CONSTRAINT few CHECK (cycle.counted_rows() < 1000);
         CREATE DOMAIN cycle.size AS integer;
         CREATE TABLE cycle.sized (size cycle.size);
         CREATE FUNCTION cycle.largest() RETURNS integer LANGUAGE sql BEGIN ATOMIC SELECT max(size)::integer FROM cycle.sized; END;
         ALTER DOMAIN cycle.size ADD CONSTRAINT below_largest CHECK (VALUE <= coalesce(cycle.largest(), 100));",
    )
    .await;
    let schema = capture(&source).await;
    let empty = capture(&copy).await;
    let rendered = schema.without(&empty).render_sql().unwrap();
    execute(&copy, &rendered.sql).await;
    let rebuilt = capture(&copy).await;
    let comparison = schema.compare(&rebuilt);
    assert!(comparison.is_identical(), "{}\n\n{}", comparison.summary(20), rendered.sql);
    assert_eq!(rebuilt.without(&empty).render_sql().unwrap().sql, rendered.sql);
}

/// A domain's default calling a `BEGIN ATOMIC` function (PostgreSQL 14+)
/// that reads a table of that domain makes a dependency cycle: the domain
/// is created without its default, which is set once the function exists.
#[tokio::test]
async fn a_cycle_through_a_domain_default_is_broken_by_setting_it_later() {
    let server = TestServer::start().await;
    if server.major_version().await < 14 {
        return;
    }
    let source = server.create_database("schema_model_domain_default_source").await;
    let copy = server.create_database("schema_model_domain_default_copy").await;
    execute(
        &source,
        "CREATE DOMAIN public.counter AS integer CONSTRAINT not_negative CHECK (VALUE >= 0);
         CREATE TABLE public.counted (number public.counter);
         CREATE FUNCTION public.counted_rows() RETURNS integer LANGUAGE sql BEGIN ATOMIC SELECT count(*)::integer FROM public.counted; END;
         ALTER DOMAIN public.counter SET DEFAULT public.counted_rows();",
    )
    .await;
    let schema = capture(&source).await;
    let empty = capture(&copy).await;
    let rendered = schema.without(&empty).render_sql().unwrap();
    execute(&copy, &rendered.sql).await;
    let rebuilt = capture(&copy).await;
    let comparison = schema.compare(&rebuilt);
    assert!(comparison.is_identical(), "{}\n\n{}", comparison.summary(20), rendered.sql);
    assert_eq!(rebuilt.without(&empty).render_sql().unwrap().sql, rendered.sql);
}

/// A `BEGIN ATOMIC` function (PostgreSQL 14+) reading a table, called by
/// the table's generated column or partition key, makes a cycle that
/// nothing added later breaks (and `pg_dump` cannot restore): the function
/// is created first as a placeholder and replaced once the table exists.
/// The rendered SQL builds the same schema, and a generated migration
/// creating it all runs up and back down.
#[tokio::test]
async fn a_cycle_through_a_generated_column_or_partition_key_is_broken_by_a_placeholder_function() {
    let server = TestServer::start().await;
    if server.major_version().await < 14 {
        return;
    }
    let cases = [
        (
            "generated",
            "CREATE TABLE public.t (x int);
             CREATE FUNCTION public.f() RETURNS int LANGUAGE sql IMMUTABLE BEGIN ATOMIC SELECT count(*)::int FROM public.t; END;
             ALTER TABLE public.t ADD COLUMN g int GENERATED ALWAYS AS (x + public.f()) STORED;",
        ),
        (
            "generated_and_default",
            "CREATE TABLE public.t (x int);
             CREATE FUNCTION public.f() RETURNS int LANGUAGE sql IMMUTABLE BEGIN ATOMIC SELECT count(*)::int FROM public.t; END;
             ALTER TABLE public.t ADD COLUMN g int GENERATED ALWAYS AS (x + public.f()) STORED,
                 ADD COLUMN d int DEFAULT public.f();",
        ),
        (
            "partition_key",
            "SET check_function_bodies = off;
             CREATE FUNCTION public.f(v int) RETURNS int LANGUAGE sql IMMUTABLE AS '';
             CREATE TABLE public.t (x int, d int DEFAULT public.f(1)) PARTITION BY RANGE (public.f(x));
             CREATE TABLE public.t_low PARTITION OF public.t FOR VALUES FROM (0) TO (100);
             CREATE OR REPLACE FUNCTION public.f(v int) RETURNS int LANGUAGE sql IMMUTABLE
                 BEGIN ATOMIC SELECT v + (SELECT count(*)::int FROM public.t); END;",
        ),
        (
            // Evaluated while the table is created (an immutable call with
            // constant arguments): a null would make the key a constant.
            "partition_key_constant_call",
            "SET check_function_bodies = off;
             CREATE FUNCTION public.f() RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 1';
             CREATE TABLE public.t (x int) PARTITION BY RANGE ((x + public.f()));
             CREATE OR REPLACE FUNCTION public.f() RETURNS int LANGUAGE sql IMMUTABLE
                 BEGIN ATOMIC SELECT count(*)::int FROM public.t; END;",
        ),
        (
            // Reached through another function, returning an array: the
            // placeholder returns '{}', not null, so `x + g()` is no constant.
            "partition_key_through_a_function",
            "SET check_function_bodies = off;
             CREATE FUNCTION public.f() RETURNS integer[] LANGUAGE sql IMMUTABLE AS 'SELECT ARRAY[1]';
             CREATE FUNCTION public.g() RETURNS integer LANGUAGE sql IMMUTABLE BEGIN ATOMIC SELECT (public.f())[1]; END;
             CREATE TABLE public.t (x integer) PARTITION BY RANGE ((x + public.g()));
             CREATE OR REPLACE FUNCTION public.f() RETURNS integer[] LANGUAGE sql IMMUTABLE
                 BEGIN ATOMIC SELECT ARRAY[count(*)::int] FROM public.t; END;",
        ),
        (
            // Evaluated while the table is created: a zero would divide by zero.
            "partition_key_dividing_by_the_call",
            "SET check_function_bodies = off;
             CREATE FUNCTION public.h() RETURNS integer LANGUAGE sql IMMUTABLE AS 'SELECT 7';
             CREATE TABLE public.t (x integer) PARTITION BY RANGE ((x + 100 / public.h()));
             CREATE OR REPLACE FUNCTION public.h() RETURNS integer LANGUAGE sql IMMUTABLE
                 BEGIN ATOMIC SELECT 7 + count(*)::int FROM public.t; END;",
        ),
    ];
    for (name, sql) in cases {
        let source = server.create_database(&format!("schema_model_placeholder_{name}")).await;
        let copy = server.create_database(&format!("schema_model_placeholder_{name}_copy")).await;
        let migrated = server.create_database(&format!("schema_model_placeholder_{name}_migrated")).await;
        execute(&source, sql).await;
        let schema = capture(&source).await;
        let empty = capture(&copy).await;
        let rendered = schema.without(&empty).render_sql().unwrap();
        assert!(rendered.sql.contains("$placeholder$BEGIN RETURN "), "{name}: {}", rendered.sql);
        execute(&copy, &rendered.sql).await;
        let comparison = schema.compare(&capture(&copy).await);
        assert!(comparison.is_identical(), "{name}: {}\n\n{}", comparison.summary(20), rendered.sql);
        // As a generated migration runs: each file commits on its own.
        let diff = SchemaDiff::new(empty.clone(), schema.clone()).generate(&SchemaDiffOptions::default()).unwrap();
        assert!(diff.manual.is_empty() && diff.down_manual.is_empty(), "{name}: {:?}", diff.manual);
        for file in &diff.up {
            execute(&migrated, file).await;
        }
        let comparison = schema.compare(&capture(&migrated).await);
        assert!(comparison.is_identical(), "{name} up: {}\n\n{}", comparison.summary(20), diff.up.join("\n"));
        for file in &diff.down {
            execute(&migrated, file).await;
        }
        let comparison = empty.compare(&capture(&migrated).await);
        assert!(comparison.is_identical(), "{name} down: {}\n\n{}", comparison.summary(20), diff.down.join("\n"));
    }
}

/// Whether a materialized view holds rows is data (an application refreshes
/// it), not schema: still captured, but two databases that only differ by
/// it compare identical, and a generated migration between them is empty.
#[tokio::test]
async fn a_materialized_view_holding_rows_or_not_is_no_schema_difference() {
    let server = TestServer::start().await;
    let filled = server.create_database("schema_model_populated_filled").await;
    let emptied = server.create_database("schema_model_populated_emptied").await;
    for database in [&filled, &emptied] {
        execute(database, "CREATE MATERIALIZED VIEW public.totals AS SELECT 1 AS n;").await;
    }
    execute(&emptied, "REFRESH MATERIALIZED VIEW public.totals WITH NO DATA;").await;
    let (filled, emptied) = (capture(&filled).await, capture(&emptied).await);
    let populated =
        |schema: &DatabaseSchema| schema.views.iter().find(|view| view.name.name == "totals").unwrap().populated;
    assert!(populated(&filled) && !populated(&emptied));
    let comparison = filled.compare(&emptied);
    assert!(comparison.is_identical(), "{}", comparison.summary(10));
    for (current, desired) in [(&filled, &emptied), (&emptied, &filled)] {
        let diff = SchemaDiff::new(current.clone(), desired.clone()).generate(&SchemaDiffOptions::default()).unwrap();
        assert!(diff.is_empty(), "{:?}\n{:?}", diff.up, diff.down);
    }
}

/// What a generated column's expression calls is the column's need on
/// every version (PostgreSQL 13 and 14 record it on the column, later
/// versions on its default expression), so the function is created first.
#[tokio::test]
async fn a_generated_column_needs_the_function_its_expression_calls() {
    let server = TestServer::start().await;
    let source = server.create_database("schema_model_generated_needs").await;
    execute(
        &source,
        "CREATE FUNCTION public.doubled(v integer) RETURNS integer LANGUAGE sql IMMUTABLE AS 'SELECT v * 2';
         CREATE TABLE public.t (x integer, g integer GENERATED ALWAYS AS (public.doubled(x)) STORED);",
    )
    .await;
    let schema = capture(&source).await;
    let table = schema.tables.iter().find(|table| table.name.name == "t").unwrap();
    let need = "function public.doubled(integer)".to_owned();
    assert!(table.depends_on.contains(&need), "{:?}", table.depends_on);
    assert_eq!(table.defaults_depend_on.get("g"), Some(&vec![need]), "{:?}", table.defaults_depend_on);
}
