use std::path::Path;

use super::*;

fn table(name: &str) -> SqlObject {
    SqlObject::Table(name_of(name))
}

fn column(table: &str, column: &str) -> SqlObject {
    SqlObject::Column { table: name_of(table), column: column.to_owned() }
}

fn all_columns(table: &str) -> SqlObject {
    SqlObject::AllColumns(name_of(table))
}

fn name_of(name: &str) -> QualifiedName {
    match name.split_once('.') {
        Some((schema, name)) => QualifiedName::qualified(schema, name),
        None => QualifiedName::unqualified(name),
    }
}

fn analyse(sql: &str) -> MigrationAnalysis {
    analyse_migration(&[("up.pre.sql", sql)])
}

fn defines(analysis: &MigrationAnalysis) -> Vec<(SqlObject, Change)> {
    analysis.defines.iter().map(|definition| (definition.object.clone(), definition.change)).collect()
}

fn uses(analysis: &MigrationAnalysis) -> Vec<SqlObject> {
    analysis.uses.iter().cloned().collect()
}

fn reasons(analysis: &MigrationAnalysis) -> Vec<String> {
    analysis.unanalysed.iter().map(ToString::to_string).collect()
}

/// `(migration, depends_on)` pairs inferred for `migrations` in order.
fn edges(migrations: &[(&str, &str)]) -> Vec<(String, String)> {
    let analyses: Vec<(&str, MigrationAnalysis)> = migrations.iter().map(|(id, sql)| (*id, analyse(sql))).collect();
    let ordered: Vec<(&str, &MigrationAnalysis)> = analyses.iter().map(|(id, analysis)| (*id, analysis)).collect();
    infer_dependencies(&ordered).into_iter().map(|dependency| (dependency.migration, dependency.depends_on)).collect()
}

fn edge(migration: &str, depends_on: &str) -> (String, String) {
    (migration.to_owned(), depends_on.to_owned())
}

// ----- definitions and uses -----------------------------------------------

#[test]
fn create_table_defines_table_columns_and_named_constraints() {
    let analysis = analyse(
        "CREATE TABLE person (
             rid uuid PRIMARY KEY DEFAULT uuidv7(),
             full_name text NOT NULL,
             CONSTRAINT person_name_not_empty CHECK (full_name <> '')
         );",
    );
    // The primary key is a constraint with an index, both named by PostgreSQL.
    assert_eq!(
        defines(&analysis),
        [
            (table("person"), Change::Create),
            (SqlObject::Index(name_of(UNNAMED)), Change::Create),
            (column("person", "full_name"), Change::Create),
            (column("person", "rid"), Change::Create),
            (SqlObject::Constraint { table: name_of("person"), name: UNNAMED.to_owned() }, Change::Create),
            (
                SqlObject::Constraint { table: name_of("person"), name: "person_name_not_empty".to_owned() },
                Change::Create
            ),
        ]
    );
    // Its own table and columns are not "used"; types, functions and operators are.
    assert_eq!(
        uses(&analysis),
        [
            SqlObject::Type(name_of("text")),
            SqlObject::Type(name_of("uuid")),
            SqlObject::Function(name_of("uuidv7")),
            SqlObject::Operator(name_of("<>")),
        ]
    );
    assert!(analysis.is_complete());
}

#[test]
fn foreign_keys_use_the_referenced_columns_or_all_columns() {
    let explicit = analyse("CREATE TABLE document (person_rid uuid REFERENCES person (rid));");
    assert!(explicit.uses.contains(&table("person")));
    assert!(explicit.uses.contains(&column("person", "rid")));

    let primary_key = analyse("ALTER TABLE document ADD FOREIGN KEY (person_rid) REFERENCES app.person;");
    assert!(primary_key.uses.contains(&all_columns("app.person")), "{:?}", primary_key.uses);
    assert!(primary_key.uses.contains(&column("document", "person_rid")));
    assert!(primary_key.uses.contains(&SqlObject::Schema("app".to_owned())));
}

#[test]
fn identifiers_are_folded_like_postgresql() {
    let analysis =
        analyse(r#"CREATE TABLE "Person" ("FullName" text, Email text); ALTER TABLE PERSON ADD COLUMN X int;"#);
    assert!(analysis.defines_object(&table("Person")));
    assert!(analysis.defines_object(&column("Person", "FullName")));
    assert!(analysis.defines_object(&column("Person", "email")));
    assert!(analysis.defines_object(&column("person", "x")));
}

#[test]
fn alter_table_defines_columns_and_alters_the_table() {
    let analysis = analyse(
        "ALTER TABLE person
             ADD COLUMN first_name text,
             ALTER COLUMN last_name SET NOT NULL,
             DROP COLUMN full_name,
             ADD CONSTRAINT person_first_name_unique UNIQUE (first_name),
             DROP CONSTRAINT person_old_check;",
    );
    assert_eq!(
        defines(&analysis),
        [
            (table("person"), Change::Alter),
            // The unique constraint's index has its name.
            (SqlObject::Index(name_of("person_first_name_unique")), Change::Create),
            (column("person", "first_name"), Change::Create),
            (column("person", "full_name"), Change::Drop),
            (column("person", "last_name"), Change::Alter),
            (
                SqlObject::Constraint { table: name_of("person"), name: "person_first_name_unique".to_owned() },
                Change::Create
            ),
            (SqlObject::Constraint { table: name_of("person"), name: "person_old_check".to_owned() }, Change::Drop),
        ]
    );
    assert!(analysis.uses.iter().all(|object| matches!(object, SqlObject::Type(_))), "{:?}", analysis.uses);
}

#[test]
fn unknown_alter_table_commands_use_every_column() {
    let analysis = analyse("ALTER TABLE person REPLICA IDENTITY FULL; ALTER TABLE person OWNER TO app;");
    assert_eq!(defines(&analysis), [(table("person"), Change::Alter)]);
    assert_eq!(uses(&analysis), [all_columns("person")]);
}

#[test]
fn create_index_defines_the_index_and_uses_table_and_columns() {
    let analysis = analyse(
        "CREATE UNIQUE INDEX CONCURRENTLY person_email_index ON app.person (lower(email)) WHERE deleted IS NULL;",
    );
    assert_eq!(
        defines(&analysis),
        [(table("app.person"), Change::Alter), (SqlObject::Index(name_of("app.person_email_index")), Change::Create)]
    );
    assert_eq!(
        uses(&analysis),
        [
            SqlObject::Schema("app".to_owned()),
            column("app.person", "deleted"),
            column("app.person", "email"),
            SqlObject::Function(name_of("lower")),
        ]
    );
}

#[test]
fn renames_and_drops() {
    let analysis = analyse(
        "ALTER TABLE person RENAME COLUMN full_name TO name;
         ALTER TABLE person RENAME TO people;
         ALTER INDEX person_email_index RENAME TO people_email_index;
         DROP TABLE IF EXISTS migration_undo, other CASCADE;
         DROP INDEX app.some_index;
         DROP TYPE mood;
         DROP SCHEMA archive;",
    );
    let expected = [
        (SqlObject::Schema("archive".to_owned()), Change::Drop),
        (table("migration_undo"), Change::Drop),
        (table("other"), Change::Drop),
        (table("people"), Change::Create),
        (table("person"), Change::Alter),
        (table("person"), Change::Rename),
        (SqlObject::Index(name_of("people_email_index")), Change::Create),
        (SqlObject::Index(name_of("person_email_index")), Change::Rename),
        (SqlObject::Index(name_of("app.some_index")), Change::Drop),
        (column("person", "full_name"), Change::Rename),
        (column("person", "name"), Change::Create),
        (SqlObject::Type(name_of("mood")), Change::Drop),
    ];
    assert_eq!(defines(&analysis), expected);
    // What else CASCADE drops is not known.
    assert_eq!(
        reasons(&analysis),
        ["up.pre.sql:4: CASCADE also drops the objects that depend on it, which are not known statically"]
    );
}

#[test]
fn types_views_sequences_schemas_and_extensions() {
    let analysis = analyse(
        "CREATE SCHEMA archive;
         CREATE EXTENSION IF NOT EXISTS citext;
         CREATE TYPE mood AS ENUM ('happy', 'sad');
         ALTER TYPE mood ADD VALUE 'calm';
         CREATE DOMAIN email_address AS citext CHECK (VALUE LIKE '%@%');
         CREATE SEQUENCE invoice_number OWNED BY invoice.number;
         CREATE VIEW archive.active_person AS SELECT p.rid, p.mood FROM person p WHERE p.active;
         CREATE MATERIALIZED VIEW person_count AS SELECT count(*) FROM person;",
    );
    let defined: Vec<SqlObject> = analysis.defines.iter().map(|definition| definition.object.clone()).collect();
    assert_eq!(
        defined,
        [
            SqlObject::Schema("archive".to_owned()),
            SqlObject::Extension("citext".to_owned()),
            SqlObject::View(name_of("person_count")),
            SqlObject::View(name_of("archive.active_person")),
            SqlObject::Sequence(name_of("invoice_number")),
            SqlObject::Type(name_of("email_address")),
            SqlObject::Type(name_of("mood")),
            SqlObject::Type(name_of("mood")),
        ]
    );
    for used in [
        column("invoice", "number"),
        column("person", "rid"),
        column("person", "mood"),
        column("person", "active"),
        SqlObject::Type(name_of("citext")),
        SqlObject::Function(name_of("count")),
    ] {
        assert!(analysis.uses.contains(&used), "{used} in {:?}", analysis.uses);
    }
    // The schema is created here, so it is not "used".
    assert!(!analysis.uses.contains(&SqlObject::Schema("archive".to_owned())));
}

#[test]
fn data_changes_use_tables_and_columns() {
    let analysis = analyse(
        "UPDATE person SET email = lower(email) WHERE email <> lower(email);
         INSERT INTO audit (person_rid, note) SELECT rid, 'x' FROM person;
         INSERT INTO log VALUES (1);
         DELETE FROM session s USING person p WHERE s.person_rid = p.rid;
         WITH recent AS (SELECT * FROM event) SELECT * FROM recent;",
    );
    assert!(analysis.defines.is_empty());
    for used in [
        column("person", "email"),
        column("audit", "person_rid"),
        column("audit", "note"),
        column("person", "rid"),
        all_columns("log"),
        column("session", "person_rid"),
        all_columns("event"),
        table("event"),
    ] {
        assert!(analysis.uses.contains(&used), "{used} in {:?}", analysis.uses);
    }
    // A qualified column belongs to the relation with that alias only.
    assert!(!analysis.uses.contains(&column("session", "rid")));
    // A CTE name is recorded as a table too: it may hide a real table of
    // that name in only part of the statement.
    assert!(analysis.uses.contains(&table("recent")));
    assert!(analysis.common_table_expressions.contains("recent"));
}

#[test]
fn system_types_and_functions_are_not_uses() {
    let analysis = analyse("ALTER TABLE t ADD COLUMN n integer DEFAULT pg_catalog.now()::int;");
    assert!(analysis.uses.iter().all(|object| !matches!(object, SqlObject::Type(_) | SqlObject::Function(_))));
}

// ----- unanalysed statements ------------------------------------------------

#[test]
fn opaque_statements_are_reported_with_file_and_line() {
    let analysis = analyse_migration(&[
        ("up.pre.sql", "CREATE TABLE a (x int);\n\n-- fill it\nDO $$ BEGIN INSERT INTO a VALUES (1); END $$;\n"),
        (
            "up.post.sql",
            "SET search_path TO app;\nSET lock_timeout = '1s';\nCREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1';\n\
             CREATE TRIGGER t AFTER INSERT ON a FOR EACH ROW EXECUTE FUNCTION f();",
        ),
    ]);
    assert_eq!(
        reasons(&analysis),
        [
            "up.pre.sql:4: the body of a DO block is not analysed",
            "up.post.sql:1: changing search_path changes how names resolve; not analysed",
            "up.post.sql:3: the body of function f is not analysed",
            "up.post.sql:4: CreateTrig statements are not analysed",
        ]
    );
    // What is known is still recorded.
    assert!(analysis.defines_object(&table("a")));
    assert!(analysis.defines_object(&SqlObject::Function(name_of("f"))));
    // The trigger's table is created by this migration, so it is not a use.
    assert!(analysis.defines_object(&table("a")) && !analysis.uses.contains(&table("a")));
}

#[test]
fn statements_the_parser_rejects_do_not_hide_the_others() {
    let analysis = analyse("CREATE TABLE a (x int);\n/* typo */ CREAT TABLE b (y int);\nCREATE TABLE c (z int);");
    assert_eq!(analysis.unanalysed.len(), 1, "{:?}", reasons(&analysis));
    let reason = &analysis.unanalysed[0];
    assert_eq!((reason.file_name.as_str(), reason.line), ("up.pre.sql", 2));
    assert!(
        reason.reason.starts_with("PostgreSQL's parser rejects it: ")
            && reason.reason.contains("syntax error at or near \"CREAT\""),
        "{}",
        reason.reason
    );
    assert!(analysis.defines_object(&table("a")));
    assert!(analysis.defines_object(&table("c")));
}

#[test]
fn comment_only_files_are_empty_and_complete() {
    let analysis = analyse("-- The Rust code does the work.\n");
    assert_eq!(analysis, MigrationAnalysis::default());
}

// ----- dependencies --------------------------------------------------------

#[test]
fn columns_depend_on_their_table_and_on_who_added_them() {
    let migrations = [
        ("create_person", "CREATE TABLE person (rid uuid PRIMARY KEY);"),
        ("add_email", "ALTER TABLE person ADD COLUMN email text;"),
        ("add_phone", "ALTER TABLE person ADD COLUMN phone text;"),
        ("phone_index", "CREATE INDEX person_phone_index ON person (phone);"),
    ];
    assert_eq!(
        edges(&migrations),
        [
            edge("add_email", "create_person"),
            edge("add_phone", "create_person"),
            edge("phone_index", "create_person"),
            edge("phone_index", "add_phone"),
        ]
    );
}

#[test]
fn dependency_reasons_name_the_objects() {
    let first = analyse("CREATE TABLE person (rid uuid);");
    let second = analyse("ALTER TABLE person ADD COLUMN phone text;");
    let third = analyse("CREATE INDEX person_phone_index ON person (phone);");
    let dependencies = infer_dependencies(&[("a", &first), ("b", &second), ("c", &third)]);
    let reasons: Vec<(String, String, Vec<String>)> = dependencies
        .into_iter()
        .map(|dependency| {
            (dependency.migration, dependency.depends_on, dependency.because.iter().map(ToString::to_string).collect())
        })
        .collect();
    assert_eq!(
        reasons,
        [
            ("b".to_owned(), "a".to_owned(), vec!["table person".to_owned()]),
            ("c".to_owned(), "a".to_owned(), vec!["table person".to_owned()]),
            ("c".to_owned(), "b".to_owned(), vec!["column person.phone".to_owned()]),
        ]
    );
}

#[test]
fn select_star_and_drops_depend_on_every_change_to_the_table() {
    let migrations = [
        ("create", "CREATE TABLE item (rid uuid);"),
        ("add_label", "ALTER TABLE item ADD COLUMN label text;"),
        ("view", "CREATE VIEW item_view AS SELECT * FROM item;"),
        ("unrelated", "CREATE TABLE other (rid uuid);"),
        ("drop", "DROP TABLE item CASCADE;"),
    ];
    assert_eq!(
        edges(&migrations),
        [
            edge("add_label", "create"),
            edge("view", "create"),
            edge("view", "add_label"),
            edge("drop", "create"),
            edge("drop", "add_label"),
            edge("drop", "view"),
        ]
    );
}

#[test]
fn renames_are_followed_and_relation_kinds_share_names() {
    let migrations = [
        ("create", "CREATE TABLE person (full_name text);"),
        ("rename_column", "ALTER TABLE person RENAME COLUMN full_name TO name;"),
        ("use_new_name", "UPDATE person SET name = trim(name);"),
        ("rename_table", "ALTER TABLE person RENAME TO people;"),
        ("view", "CREATE VIEW people_names AS SELECT name FROM people;"),
        ("select_view", "SELECT * FROM people_names;"),
    ];
    assert_eq!(
        edges(&migrations),
        [
            edge("rename_column", "create"),
            edge("use_new_name", "create"),
            edge("use_new_name", "rename_column"),
            edge("rename_table", "create"),
            edge("rename_table", "rename_column"),
            edge("rename_table", "use_new_name"),
            edge("view", "rename_table"),
            edge("select_view", "view"),
        ]
    );
}

#[test]
fn dropping_a_column_waits_for_everything_that_used_it() {
    let migrations = [
        ("create", "CREATE TABLE person (rid uuid, nickname text);"),
        ("index", "CREATE INDEX person_nickname_index ON person (nickname);"),
        ("backfill", "UPDATE person SET nickname = 'x' WHERE nickname IS NULL;"),
        ("other_column", "UPDATE person SET rid = rid;"),
        ("drop", "ALTER TABLE person DROP COLUMN nickname;"),
    ];
    let edges = edges(&migrations);
    for earlier in ["create", "index", "backfill"] {
        assert!(edges.contains(&edge("drop", earlier)), "drop after {earlier}: {edges:?}");
    }
    assert!(!edges.contains(&edge("drop", "other_column")), "{edges:?}");
}

#[test]
fn unqualified_names_match_any_schema() {
    let migrations = [
        ("schema", "CREATE SCHEMA app;"),
        ("create", "CREATE TABLE app.person (rid uuid);"),
        ("use_unqualified", "INSERT INTO person (rid) VALUES (gen_random_uuid());"),
        ("other_schema", "CREATE TABLE archive.person (rid uuid);"),
    ];
    let edges = edges(&migrations);
    assert!(edges.contains(&edge("create", "schema")));
    assert!(edges.contains(&edge("use_unqualified", "create")));
    // archive.person is not app.person, and archive was never created here.
    assert!(!edges.contains(&edge("other_schema", "create")));
}

#[test]
fn undefined_types_and_functions_may_come_from_extensions() {
    let migrations = [
        ("extension", "CREATE EXTENSION citext;"),
        ("own_type", "CREATE TYPE mood AS ENUM ('happy');"),
        ("uses_own_type", "CREATE TABLE a (m mood);"),
        ("uses_citext", "CREATE TABLE b (e citext);"),
    ];
    assert_eq!(edges(&migrations), [edge("uses_own_type", "own_type"), edge("uses_citext", "extension")]);
}

#[test]
fn independent_migrations_have_no_edges() {
    let migrations = [
        ("a", "CREATE TABLE a (x int);"),
        ("b", "CREATE TABLE b (y int);"),
        ("c", "ALTER TABLE a ADD COLUMN z int;"),
        ("d", "ALTER TABLE a ADD COLUMN w int;"),
        ("e", "CREATE INDEX b_y ON b (y);"),
    ];
    assert_eq!(edges(&migrations), [edge("c", "a"), edge("d", "a"), edge("e", "b")]);
}

// ----- the example's migrations -------------------------------------------

/// The up SQL of an example migration, as `(file_name, sql)` in run order.
fn example_up_files(migration: &str) -> Vec<(String, String)> {
    let crate_directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/sqlx-schema-example");
    let (layout, settings) = sqlx_schema_layout::MigrationsLayout::locate(&crate_directory).unwrap();
    let tree = layout.scan(&settings).unwrap();
    let (_, scanned) = tree.find(migration).unwrap_or_else(|| panic!("no example migration {migration}"));
    let loaded = scanned.load().unwrap();
    loaded.up.pre.iter().chain(&loaded.up.post).map(|file| (file.file_name.clone(), file.sql.clone())).collect()
}

#[test]
fn example_migrations_on_the_main_line() {
    let ids = [
        "0001_create_person",
        "0002_add_email",
        "0003_email_index",
        "0004_split_name",
        "0005_normalize_names",
        "0006_document_whitespace",
        "0008_lowercase_email",
        "0009_display_name_index",
        "0010_add_phone",
        "0011_phone_index",
    ];
    let analyses: Vec<MigrationAnalysis> = ids
        .iter()
        .map(|id| {
            let files = example_up_files(id);
            let files: Vec<(&str, &str)> = files.iter().map(|(name, sql)| (name.as_str(), sql.as_str())).collect();
            analyse_migration(&files)
        })
        .collect();
    for (id, analysis) in ids.iter().zip(&analyses) {
        assert!(analysis.is_complete(), "{id}: {:?}", reasons(analysis));
    }
    let ordered: Vec<(&str, &MigrationAnalysis)> = ids.iter().copied().zip(&analyses).collect();
    let edges: Vec<(String, String)> = infer_dependencies(&ordered)
        .into_iter()
        .map(|dependency| (dependency.migration, dependency.depends_on))
        .collect();
    assert_eq!(
        edges,
        [
            edge("0002_add_email", "0001_create_person"),
            edge("0003_email_index", "0001_create_person"),
            edge("0003_email_index", "0002_add_email"),
            edge("0004_split_name", "0001_create_person"),
            edge("0005_normalize_names", "0001_create_person"),
            // The phone and email work does not depend on the name split, and
            // 0005's dependency on 0004 is in its Rust code, which is why
            // it declares it in the settings file.
            edge("0008_lowercase_email", "0001_create_person"),
            edge("0008_lowercase_email", "0002_add_email"),
            edge("0009_display_name_index", "0001_create_person"),
            edge("0009_display_name_index", "0005_normalize_names"),
            edge("0010_add_phone", "0001_create_person"),
            edge("0011_phone_index", "0001_create_person"),
            edge("0011_phone_index", "0010_add_phone"),
        ]
    );
}

#[test]
fn transaction_control_is_found_wherever_it_is() {
    let analysis = analyse_migration(&[
        ("up.pre.sql", "CREATE TABLE a (x int);\nCOMMIT;\nBEGIN;\nINSERT INTO a VALUES (1);"),
        ("up.post.sql", "SAVEPOINT s;\nROLLBACK TO SAVEPOINT s;\nSELECT 1;"),
    ]);
    let found: Vec<(String, usize)> =
        analysis.transaction_control().map(|statement| (statement.file_name.clone(), statement.line)).collect();
    assert_eq!(
        found,
        [
            ("up.pre.sql".to_owned(), 2),
            ("up.pre.sql".to_owned(), 3),
            ("up.post.sql".to_owned(), 1),
            ("up.post.sql".to_owned(), 2),
        ]
    );
    assert_eq!(analyse("SET lock_timeout = '1s'; SELECT 1;").transaction_control().count(), 0);
}

#[test]
fn a_byte_order_mark_is_not_sql() {
    let analysis = analyse("\u{feff}CREATE TABLE a (x int);\nCOMMIT;");
    assert!(analysis.defines_object(&table("a")));
    let lines: Vec<usize> = analysis.unanalysed.iter().map(|statement| statement.line).collect();
    assert_eq!(lines, [2], "{:?}", reasons(&analysis));
}

// ----- review findings (section A): each scenario must keep its edge -------

/// Whether the analysis infers `migration` → `depends_on` for `migrations`.
fn has_edge(migrations: &[(&str, &str)], migration: &str, depends_on: &str) -> bool {
    edges(migrations).contains(&edge(migration, depends_on))
}

#[test]
fn a1_a_drop_waits_for_the_removal_of_what_depends_on_it() {
    // A view on the table is dropped first.
    let view = [
        ("m1", "CREATE TABLE a (x int);"),
        ("m2", "CREATE VIEW v AS SELECT x FROM a;"),
        ("m3", "DROP VIEW v;"),
        ("m4", "DROP TABLE a;"),
    ];
    assert!(has_edge(&view, "m4", "m3"), "{:?}", edges(&view));
    // A foreign key to the table is dropped first (its name made up by PostgreSQL).
    let foreign_key = [
        ("m1", "CREATE TABLE a (id int PRIMARY KEY);"),
        ("m2", "CREATE TABLE b (a_id int REFERENCES a (id));"),
        ("m3", "ALTER TABLE b DROP CONSTRAINT b_a_id_fkey;"),
        ("m4", "DROP TABLE a;"),
    ];
    assert!(has_edge(&foreign_key, "m4", "m3"), "{:?}", edges(&foreign_key));
    // A view on the column is dropped first.
    let column = [
        ("m1", "CREATE TABLE t (c int, d int);"),
        ("m2", "CREATE VIEW v AS SELECT c FROM t;"),
        ("m3", "DROP VIEW v;"),
        ("m4", "ALTER TABLE t DROP COLUMN c;"),
    ];
    assert!(has_edge(&column, "m4", "m3"), "{:?}", edges(&column));
    // The column of the type is dropped first.
    let enum_type = [
        ("m1", "CREATE TYPE mood AS ENUM ('happy');"),
        ("m2", "ALTER TABLE t ADD COLUMN m mood;"),
        ("m3", "ALTER TABLE t DROP COLUMN m;"),
        ("m4", "DROP TYPE mood;"),
    ];
    assert!(has_edge(&enum_type, "m4", "m3"), "{:?}", edges(&enum_type));
    // Transitively: a view on a view.
    let chain = [
        ("m1", "CREATE TABLE a (x int);"),
        ("m2", "CREATE VIEW v AS SELECT x FROM a;"),
        ("m3", "CREATE VIEW w AS SELECT x FROM v;"),
        ("m4", "DROP VIEW w;"),
        ("m5", "DROP VIEW v;"),
        ("m6", "DROP TABLE a;"),
    ];
    assert!(has_edge(&chain, "m6", "m4") && has_edge(&chain, "m6", "m5"), "{:?}", edges(&chain));
    // Unrelated changes to a dependent are not pulled in.
    let unrelated = [
        ("m1", "CREATE TABLE a (id int PRIMARY KEY);"),
        ("m2", "CREATE TABLE b (a_id int REFERENCES a (id));"),
        ("m3", "ALTER TABLE b ADD COLUMN note text;"),
        ("m4", "DROP TABLE a;"),
    ];
    assert!(!has_edge(&unrelated, "m4", "m3"), "{:?}", edges(&unrelated));
}

#[test]
fn a2_cascade_is_not_analysed() {
    for sql in ["DROP TABLE a CASCADE;", "ALTER TABLE t DROP COLUMN c CASCADE;", "DROP TYPE mood CASCADE;"] {
        let analysis = analyse(sql);
        assert_eq!(
            reasons(&analysis),
            ["up.pre.sql:1: CASCADE also drops the objects that depend on it, which are not known statically"],
            "{sql}"
        );
        assert!(!analysis.defines.is_empty(), "{sql}: what it drops by name is still recorded");
    }
}

#[test]
fn a3_foreign_keys_and_on_conflict_need_the_unique_constraint_or_index() {
    let primary_key = [
        ("m1", "CREATE TABLE a (id int);"),
        ("m2", "ALTER TABLE a ADD CONSTRAINT a_pk PRIMARY KEY (id);"),
        ("m3", "CREATE TABLE b (a_id int REFERENCES a (id));"),
    ];
    assert!(has_edge(&primary_key, "m3", "m2"), "{:?}", edges(&primary_key));
    let unique_index = [
        ("m1", "CREATE TABLE t (x int);"),
        ("m2", "CREATE UNIQUE INDEX t_x ON t (x);"),
        ("m3", "INSERT INTO t (x) VALUES (1) ON CONFLICT (x) DO NOTHING;"),
    ];
    assert!(has_edge(&unique_index, "m3", "m2"), "{:?}", edges(&unique_index));
}

#[test]
fn a9_a10_names_postgresql_chose_and_constraints_with_their_index() {
    let unnamed_constraint =
        [("m1", "CREATE TABLE t (x int UNIQUE);"), ("m2", "ALTER TABLE t DROP CONSTRAINT t_x_key;")];
    assert!(has_edge(&unnamed_constraint, "m2", "m1"));
    let unnamed_index =
        [("m1", "CREATE TABLE t (x int);"), ("m2", "CREATE INDEX ON t (x);"), ("m3", "DROP INDEX t_x_idx;")];
    assert!(has_edge(&unnamed_index, "m3", "m2"), "{:?}", edges(&unnamed_index));
    let renamed_backing_index = [
        ("m1", "CREATE TABLE t (x int);"),
        ("m2", "ALTER TABLE t ADD CONSTRAINT t_u UNIQUE (x);"),
        ("m3", "ALTER INDEX t_u RENAME TO t_v;"),
        ("m4", "ALTER TABLE t DROP CONSTRAINT t_v;"),
    ];
    assert!(has_edge(&renamed_backing_index, "m4", "m3"), "{:?}", edges(&renamed_backing_index));
    let using_index = [
        ("m1", "CREATE TABLE t (x int);"),
        ("m2", "CREATE UNIQUE INDEX t_x ON t (x);"),
        ("m3", "ALTER TABLE t ADD CONSTRAINT t_x_unique UNIQUE USING INDEX t_x;"),
    ];
    assert!(has_edge(&using_index, "m3", "m2"), "{:?}", edges(&using_index));
    // Creating something new does not depend on names PostgreSQL chose elsewhere.
    let independent = [
        ("m1", "CREATE TABLE t (x int PRIMARY KEY);"),
        ("m2", "CREATE TABLE u (y int);"),
        ("m3", "CREATE INDEX u_y ON u (y);"),
        ("m4", "CREATE INDEX ON u (y);"),
    ];
    assert_eq!(edges(&independent), [edge("m3", "m2"), edge("m4", "m2")]);
}

#[test]
fn a4_sequences_and_relations_named_in_strings() {
    let serial = [("m1", "CREATE TABLE t (id serial);"), ("m2", "SELECT setval('t_id_seq', 10);")];
    assert!(has_edge(&serial, "m2", "m1"));
    let identity =
        [("m1", "CREATE TABLE t (id int GENERATED ALWAYS AS IDENTITY);"), ("m2", "SELECT nextval('t_id_seq');")];
    assert!(has_edge(&identity, "m2", "m1"));
    let sequence = [("m1", "CREATE SEQUENCE app.s;"), ("m2", "SELECT nextval('App.S'), currval('app.s');")];
    assert!(has_edge(&sequence, "m2", "m1"));
    let regclass = [("m1", "CREATE TABLE t (x int);"), ("m2", "SELECT pg_relation_size('t'::regclass);")];
    assert!(has_edge(&regclass, "m2", "m1"));
}

#[test]
fn a11_inheriting_tables_see_columns_added_to_the_parent() {
    let inherits = [
        ("m1", "CREATE TABLE parent (id int);"),
        ("m2", "CREATE TABLE child () INHERITS (parent);"),
        ("m3", "ALTER TABLE parent ADD COLUMN c int;"),
        ("m4", "UPDATE child SET c = 1;"),
    ];
    assert!(has_edge(&inherits, "m4", "m3"), "{:?}", edges(&inherits));
    let partition = [
        ("m1", "CREATE TABLE parent (id int) PARTITION BY RANGE (id);"),
        ("m2", "CREATE TABLE child PARTITION OF parent FOR VALUES FROM (0) TO (10);"),
        ("m3", "ALTER TABLE parent ADD COLUMN c int;"),
        ("m4", "SELECT c FROM child;"),
    ];
    assert!(has_edge(&partition, "m4", "m3"), "{:?}", edges(&partition));
    let attached = [
        ("m1", "CREATE TABLE parent (id int) PARTITION BY RANGE (id);"),
        ("m2", "CREATE TABLE child (id int);"),
        ("m3", "ALTER TABLE parent ATTACH PARTITION child FOR VALUES FROM (0) TO (10);"),
        ("m4", "ALTER TABLE parent ADD COLUMN c int;"),
        ("m5", "UPDATE child SET c = 1;"),
    ];
    assert!(has_edge(&attached, "m5", "m4"), "{:?}", edges(&attached));
    // Dropping the child needs the link's creator first.
    let detached = [
        ("m1", "CREATE TABLE parent (id int);"),
        ("m2", "CREATE TABLE child () INHERITS (parent);"),
        ("m3", "DROP TABLE parent;"),
    ];
    assert!(has_edge(&detached, "m3", "m2"), "{:?}", edges(&detached));
}

#[test]
fn a12_enum_values_and_composite_attributes_need_review() {
    for sql in [
        "ALTER TYPE mood ADD VALUE 'calm';",
        "ALTER TYPE mood RENAME VALUE 'sad' TO 'blue';",
        "ALTER TYPE address ADD ATTRIBUTE zip text;",
    ] {
        let analysis = analyse(sql);
        assert_eq!(analysis.unanalysed.len(), 1, "{sql}");
        assert!(analysis.defines.iter().any(|definition| matches!(definition.object, SqlObject::Type(_))), "{sql}");
    }
}

#[test]
fn a5_a6_a7_a8_select_into_grants_merge_and_constraints() {
    let select_into = analyse("SELECT * INTO archive FROM person;");
    assert!(select_into.defines_object(&table("archive")) && select_into.uses.contains(&all_columns("person")));

    let grants = [
        ("m1", "CREATE TABLE t (x int);"),
        ("m2", "GRANT SELECT ON t TO reader;"),
        ("m3", "REVOKE SELECT ON t FROM reader;"),
    ];
    assert!(has_edge(&grants, "m3", "m2"), "{:?}", edges(&grants));
    let schema_grant = analyse("GRANT USAGE ON SCHEMA app TO reader;");
    assert!(schema_grant.defines_object(&SqlObject::Schema("app".to_owned())), "{:?}", schema_grant.defines);

    let merge = analyse("MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET c = s.c;");
    assert!(merge.uses.contains(&all_columns("t")));
    let upsert = analyse("INSERT INTO t (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET c = excluded.c;");
    assert!(upsert.uses.contains(&column("t", "c")) && upsert.uses.contains(&all_columns("t")));

    let exclude =
        analyse("ALTER TABLE booking ADD CONSTRAINT no_overlap EXCLUDE USING gist (room WITH =, during WITH &&);");
    assert!(exclude.uses.contains(&column("booking", "room")) && exclude.uses.contains(&column("booking", "during")));
}

#[test]
fn a13_a14_extensions_their_operators_and_dropping_them() {
    let dropped =
        [("m1", "CREATE EXTENSION citext;"), ("m2", "CREATE TABLE t (e citext);"), ("m3", "DROP EXTENSION citext;")];
    assert!(has_edge(&dropped, "m3", "m2"), "{:?}", edges(&dropped));
    let operator_class = [
        ("m1", "CREATE EXTENSION pg_trgm;"),
        ("m2", "CREATE TABLE t (name text);"),
        ("m3", "CREATE INDEX t_name ON t USING gin (name gin_trgm_ops);"),
    ];
    assert!(has_edge(&operator_class, "m3", "m1"), "{:?}", edges(&operator_class));
    let operator = [("m1", "CREATE EXTENSION pg_trgm;"), ("m2", "SELECT 1 FROM t WHERE name % 'x';")];
    assert!(has_edge(&operator, "m2", "m1"), "{:?}", edges(&operator));
    let in_schema = analyse("CREATE EXTENSION pg_trgm SCHEMA ext;");
    assert!(in_schema.uses.contains(&SqlObject::Schema("ext".to_owned())));
}

#[test]
fn a15_a16_a19_shadowing_search_path_and_table_level_changes() {
    let shadowed = analyse("WITH person AS (SELECT * FROM person) SELECT * FROM person;");
    assert!(shadowed.uses.contains(&table("person")) && shadowed.uses.contains(&all_columns("person")));

    let set_config = analyse("SELECT set_config('search_path', 'app', false);");
    assert_eq!(
        reasons(&set_config),
        ["up.pre.sql:1: set_config('search_path', ...) changes how names resolve; not analysed"]
    );
    assert!(analyse("SELECT set_config('application_name', 'x', false);").is_complete());
    // The reset a squash puts between merged files returns to the search
    // path every file starts with, which is what the analysis assumes.
    let reset =
        analyse(&format!("CREATE TABLE a (x int);\n{}\nCREATE TABLE b (x int);", crate::executor::RESET_SESSION));
    assert!(reset.is_complete(), "{:?}", reasons(&reset));

    let row_security = [
        ("m1", "CREATE TABLE t (x int);"),
        ("m2", "ALTER TABLE t ENABLE ROW LEVEL SECURITY;"),
        ("m3", "ALTER TABLE t DISABLE ROW LEVEL SECURITY;"),
        ("m4", "ALTER TABLE t OWNER TO app;"),
    ];
    let edges = edges(&row_security);
    assert!(edges.contains(&edge("m3", "m2")) && edges.contains(&edge("m4", "m3")), "{edges:?}");
}

#[test]
fn a20_creating_a_relation_is_not_using_it() {
    for (sql, expected) in [
        ("CREATE SEQUENCE s;", vec![]),
        ("CREATE TABLE t2 AS SELECT x FROM t;", vec![table("t"), column("t", "x")]),
        ("CREATE MATERIALIZED VIEW mv AS SELECT x FROM t;", vec![table("t"), column("t", "x")]),
        (
            "CREATE VIEW app.v AS SELECT x FROM t;",
            vec![SqlObject::Schema("app".to_owned()), table("t"), column("t", "x")],
        ),
    ] {
        assert_eq!(uses(&analyse(sql)), expected, "{sql}");
    }
    // Real uses of an existing relation stay, also one of the same name in
    // another (or an unknown) schema.
    let copy = analyse("CREATE TABLE app.t AS SELECT x FROM t;");
    assert!(copy.uses.contains(&table("t")) && copy.uses.contains(&column("t", "x")), "{:?}", copy.uses);
    let index = analyse("CREATE INDEX i ON t (x);");
    assert_eq!(uses(&index), [column("t", "x")]);
    let created_then_used =
        [("m1", "CREATE SEQUENCE s;"), ("m2", "CREATE SEQUENCE other;"), ("m3", "SELECT nextval('s');")];
    assert_eq!(edges(&created_then_used), [edge("m3", "m1")]);
}
