//! Adopting a database without migrations, and generating a migration from
//! a database changed by hand.

mod squash_support;
mod support;

use std::fs;
use std::path::Path;
use std::sync::Arc;

use sqlx_schema::adoption::SchemaAdoption;
use sqlx_schema::generation::MigrationGeneration;
use sqlx_schema::layout::{MigrationsLayout, RecordKind};
use sqlx_schema::release_cut::ReleaseCut;
use sqlx_schema::schema::{DatabaseSchema, RenameAnswer, SchemaDiffOptions};
use sqlx_schema::sqlx::{self, AssertSqlSafe, Connection};
use sqlx_schema::verify::{VerificationOptions, VerificationReport, Verifier};
use sqlx_schema::{MigrationCatalog, ReleaseMatch, Runner};
use sqlx_schema_example::ExampleVerificationHooks;
use squash_support::{MigrationsCopy, catalog_of};
use support::{TestDatabase, TestServer};

async fn execute(database: &TestDatabase, sql: &str) {
    let mut connection = database.connect().await;
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).execute(&mut connection).await.unwrap();
    database.close(connection).await;
}

async fn capture(database: &TestDatabase) -> DatabaseSchema {
    let mut connection = database.connect().await;
    let schema = DatabaseSchema::capture(&mut connection).await.unwrap();
    database.close(connection).await;
    schema
}

async fn start_verifier(server: &TestServer, catalog: Arc<MigrationCatalog>, hooks: bool) -> Verifier {
    let mut builder = Verifier::builder(catalog, server.scratch_source())
        .options(server.verification_options(VerificationOptions::default()).await);
    if hooks {
        builder = builder.hooks(Arc::new(ExampleVerificationHooks));
    }
    builder.start().await.unwrap()
}

async fn verify(server: &TestServer, catalog: Arc<MigrationCatalog>, hooks: bool) -> VerificationReport {
    let verifier = start_verifier(server, catalog, hooks).await;
    let report = verifier.run().await.unwrap();
    verifier.shutdown().await.unwrap();
    report
}

/// A new, empty migration set in `<target>/tmp/<name>/`.
fn new_migration_set(name: &str) -> MigrationsLayout {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("migrations").join("dev")).unwrap();
    fs::write(root.join("sqlx-schema.toml"), "naming = \"sequence\"\n").unwrap();
    MigrationsLayout::locate(&root).unwrap().0
}

/// An existing database becomes the first release: the baseline builds its
/// schema, the cut records it, and `stamp` puts the database on it.
#[tokio::test]
async fn an_adopted_database_is_cut_and_stamped() {
    let server = TestServer::start().await;
    let existing = server.create_database("adopt_existing").await;
    execute(
        &existing,
        "CREATE SCHEMA app;
         CREATE TYPE app.status AS ENUM ('new', 'done');
         CREATE TABLE app.task (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, title text NOT NULL,
                                status app.status NOT NULL DEFAULT 'new');
         CREATE TABLE app.comment (id serial PRIMARY KEY, task_id bigint NOT NULL REFERENCES app.task (id), body text);
         CREATE INDEX comment_task ON app.comment (task_id);
         CREATE VIEW app.open_tasks AS SELECT id, title FROM app.task WHERE status = 'new';",
    )
    .await;
    let layout = new_migration_set("adopt_existing");
    let empty = Arc::new(catalog_of(&layout.crate_directory));
    let source = capture(&existing).await;

    let verifier = start_verifier(&server, empty.clone(), false).await;
    let adopted = SchemaAdoption::adopt(&verifier, &empty, &layout, &source, "baseline").await.unwrap();
    verifier.shutdown().await.unwrap();
    assert_eq!(adopted.files, ["migrations/dev/0001_baseline/up.pre.sql"]);
    assert!(adopted.not_rendered.is_empty(), "{adopted}");
    assert!(adopted.to_string().contains("checked on a scratch database"), "{adopted}");
    let sql = fs::read_to_string(layout.development_path().join("0001_baseline/up.pre.sql")).unwrap();
    assert!(sql.contains("CREATE TABLE app.task"), "{sql}");

    // The adopted set verifies, is cut, and the existing database is stamped onto it.
    let adopted_catalog = Arc::new(catalog_of(&layout.crate_directory));
    let report = verify(&server, adopted_catalog.clone(), false).await;
    assert!(!report.has_failures(), "{report}");
    let built = report.built_schema("development").unwrap();
    ReleaseCut::plan(&adopted_catalog, &layout, "R1", RecordKind::Hash).unwrap().apply(built).unwrap();
    let released = Arc::new(catalog_of(&layout.crate_directory));
    let runner = Runner::builder(released.clone(), existing.connect_options()).build().unwrap();
    let verifier = start_verifier(&server, released.clone(), false).await;
    verifier.stamp(&runner, "R1").await.unwrap();
    verifier.shutdown().await.unwrap();
    let release_1 = released.find_release("R1").unwrap();
    assert_eq!(runner.status().await.unwrap().release, ReleaseMatch::Exactly(release_1));
    assert!(!runner.verify_schema().await.unwrap().has_differences());

    // A set that has migrations is not adopted into.
    let verifier = start_verifier(&server, released.clone(), false).await;
    let refused = SchemaAdoption::adopt(&verifier, &released, &layout, &source, "again").await.unwrap_err();
    verifier.shutdown().await.unwrap();
    assert!(refused.to_string().contains("already has migrations"), "{refused}");
}

/// What the model cannot describe is listed in the baseline and the report.
#[tokio::test]
async fn adopting_lists_what_is_left_by_hand() {
    let server = TestServer::start().await;
    let existing = server.create_database("adopt_with_rule").await;
    execute(
        &existing,
        "CREATE TABLE cache (key text PRIMARY KEY); CREATE RULE keep AS ON DELETE TO cache DO INSTEAD NOTHING;",
    )
    .await;
    let layout = new_migration_set("adopt_with_rule");
    let empty = Arc::new(catalog_of(&layout.crate_directory));
    let verifier = start_verifier(&server, empty.clone(), false).await;
    let adopted =
        SchemaAdoption::adopt(&verifier, &empty, &layout, &capture(&existing).await, "baseline").await.unwrap();
    verifier.shutdown().await.unwrap();
    assert_eq!(adopted.not_rendered, ["rule public.cache.keep"]);
    let sql = fs::read_to_string(layout.development_path().join("0001_baseline/up.pre.sql")).unwrap();
    assert!(sql.contains("--   rule public.cache.keep\n"), "{sql}");
    assert!(adopted.to_string().contains("until the baseline creates them, `stamp` finds the schemas different"));
}

/// A development database changed by hand becomes a development migration;
/// a renamed column is asked about, and the answer keeps its data.
#[tokio::test]
async fn a_generated_migration_turns_development_into_the_changed_database() {
    let copy = MigrationsCopy::new("generate_migration");
    let catalog = Arc::new(copy.catalog());
    let server = TestServer::start().await;
    let changed = server.create_database("generate_changed").await;
    changed.runner().upgrade_to("development").await.unwrap();
    execute(
        &changed,
        "ALTER TABLE person RENAME COLUMN phone TO mobile;
         CREATE TABLE note (rid uuid PRIMARY KEY DEFAULT uuidv7(), person_rid uuid NOT NULL REFERENCES person (rid),
                            body text NOT NULL);
         CREATE INDEX note_person ON note (person_rid);
         CREATE VIEW person_mobiles AS SELECT rid, mobile FROM person;",
    )
    .await;
    let desired = capture(&changed).await;

    let verifier = start_verifier(&server, catalog.clone(), true).await;
    let generation = MigrationGeneration::prepare(&verifier, &catalog, copy.layout(), desired.clone()).await.unwrap();
    let questions = generation.rename_questions();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].subject(), "public.person.phone");
    assert_eq!(questions[0].candidates[0].name, "mobile");
    let unanswered = MigrationGeneration::prepare(&verifier, &catalog, copy.layout(), desired.clone())
        .await
        .unwrap()
        .write(&verifier, &catalog, copy.layout(), "add_notes", &SchemaDiffOptions::default())
        .await
        .unwrap_err();
    assert!(unanswered.to_string().contains("--rename public.person.phone=<new name>"), "{unanswered}");

    let options =
        SchemaDiffOptions { renames: vec![RenameAnswer::parse("person.phone=mobile").unwrap()], ..Default::default() };
    let generated = generation.write(&verifier, &catalog, copy.layout(), "add_notes", &options).await.unwrap();
    verifier.shutdown().await.unwrap();
    assert_eq!(
        generated.files,
        ["migrations/dev/0012_add_notes/up.pre.sql", "migrations/dev/0012_add_notes/down.pre.sql"],
        "{generated}"
    );
    assert!(generated.diff.manual.is_empty(), "{generated}");
    let text = generated.to_string();
    assert!(text.contains("rename: column public.person.phone -> mobile"), "{text}");
    assert!(text.contains("PASS  after the up SQL the schema is the desired one"), "{text}");
    assert!(text.contains("PASS  the down SQL restores the schema before the up SQL"), "{text}");
    let up = fs::read_to_string(copy.development_folder().join("0012_add_notes/up.pre.sql")).unwrap();
    assert!(up.contains("ALTER TABLE public.person RENAME COLUMN phone TO mobile;"), "{up}");
    assert!(!up.contains("DROP COLUMN"), "{up}");

    // The migration set with the generated migration verifies, and its
    // development build has the changed database's schema.
    let after = Arc::new(copy.catalog());
    let report = verify(&server, after, true).await;
    assert!(!report.has_failures(), "{report}");
    let comparison = desired.compare(report.built_schema("development").unwrap());
    assert!(comparison.is_identical(), "{}", comparison.summary(10));
}

/// `[schema] schemas` limits what is adopted and generated: an unmanaged
/// schema in the database is left out of both.
#[tokio::test]
async fn adopting_and_generating_keep_to_the_managed_schemas() {
    let server = TestServer::start().await;
    let existing = server.create_database("adopt_scoped").await;
    execute(
        &existing,
        "CREATE SCHEMA app; CREATE TABLE app.task (id int PRIMARY KEY, title text);
         CREATE SCHEMA audit; CREATE TABLE audit.entry (id int, what text);",
    )
    .await;
    let layout = new_migration_set("adopt_scoped");
    fs::write(layout.settings_path(), "naming = \"sequence\"\n\n[schema]\nschemas = [\"app\"]\n").unwrap();
    let empty = Arc::new(catalog_of(&layout.crate_directory));
    let verifier = start_verifier(&server, empty.clone(), false).await;
    SchemaAdoption::adopt(&verifier, &empty, &layout, &capture(&existing).await, "baseline").await.unwrap();
    verifier.shutdown().await.unwrap();
    let sql = fs::read_to_string(layout.development_path().join("0001_baseline/up.pre.sql")).unwrap();
    assert!(sql.contains("CREATE TABLE app.task"), "{sql}");
    assert!(!sql.contains("audit"), "{sql}");

    execute(&existing, "ALTER TABLE app.task ADD COLUMN done boolean; CREATE TABLE audit.other (id int);").await;
    let catalog = Arc::new(catalog_of(&layout.crate_directory));
    let verifier = start_verifier(&server, catalog.clone(), false).await;
    let generation =
        MigrationGeneration::prepare(&verifier, &catalog, &layout, capture(&existing).await).await.unwrap();
    let generated =
        generation.write(&verifier, &catalog, &layout, "add_done", &SchemaDiffOptions::default()).await.unwrap();
    verifier.shutdown().await.unwrap();
    let up = fs::read_to_string(layout.development_path().join("0002_add_done/up.pre.sql")).unwrap();
    assert!(up.contains("ALTER TABLE app.task ADD COLUMN done boolean;"), "{up}");
    assert!(!up.contains("audit"), "{up}");
    assert!(generated.diff.manual.is_empty(), "{generated}");
}

/// When something is left by hand, what is left after the up SQL may
/// differ, but only by what the diff could not generate: generated SQL
/// that misses a change it could make still fails the check.
#[tokio::test]
async fn a_generated_migration_missing_a_change_fails_even_with_changes_left_by_hand() {
    use sqlx_schema::verify::{GeneratedSql, GenerationTarget};
    let copy = MigrationsCopy::new("generate_missing_change");
    let catalog = Arc::new(copy.catalog());
    let server = TestServer::start().await;
    let changed = server.create_database("generate_missing_change").await;
    changed.runner().upgrade_to("development").await.unwrap();
    execute(&changed, "ALTER TABLE person DROP COLUMN phone; CREATE TABLE note (id int);").await;
    let desired = capture(&changed).await;
    let verifier = start_verifier(&server, catalog.clone(), true).await;
    let empty = verifier.empty_schema().await.unwrap();
    let target = GenerationTarget { desired: &desired.without(&empty), scope: &[], empty: &empty };
    let development = catalog.tree().development();
    // The column drop is left by hand; the new table is forgotten.
    let check = verifier
        .check_generated_migration(
            development,
            &GeneratedSql { up: &["SELECT 1;".to_owned()], down: &[], left_by_hand: true, down_left_by_hand: false },
            &target,
        )
        .await
        .unwrap();
    assert!(check.has_failures(), "{}", check.report);
    let text = check.report.to_string();
    assert!(text.contains("misses changes it could make: DROP INDEX public.person_phone_index;"), "{text}");
    assert!(text.contains("CREATE TABLE public.note"), "{text}");
    // With the index dropped and the table created, only the column drop
    // left by hand differs: a warning.
    let check = verifier
        .check_generated_migration(
            development,
            &GeneratedSql {
                up: &["DROP INDEX public.person_phone_index; CREATE TABLE public.note (id integer);".to_owned()],
                down: &["DROP TABLE public.note; CREATE INDEX person_phone_index ON public.person (phone);".to_owned()],
                left_by_hand: true,
                down_left_by_hand: false,
            },
            &target,
        )
        .await
        .unwrap();
    verifier.shutdown().await.unwrap();
    assert!(!check.has_failures(), "{}", check.report);
    assert!(check.report.to_string().contains("as expected, what is left by hand still differs"), "{}", check.report);
}

/// An enum label added and used in the same change: the generated
/// migration adds the label in `up.pre.sql`, which commits on its own, and
/// uses it in `up.pre.2.sql`.
#[tokio::test]
async fn a_generated_migration_commits_added_enum_labels_before_using_them() {
    let server = TestServer::start().await;
    let existing = server.create_database("generate_enum_label").await;
    execute(
        &existing,
        "CREATE TYPE public.status AS ENUM ('new', 'done');
         CREATE TABLE public.task (id int PRIMARY KEY, status public.status NOT NULL DEFAULT 'new');",
    )
    .await;
    let layout = new_migration_set("generate_enum_label");
    let empty = Arc::new(catalog_of(&layout.crate_directory));
    let verifier = start_verifier(&server, empty.clone(), false).await;
    SchemaAdoption::adopt(&verifier, &empty, &layout, &capture(&existing).await, "baseline").await.unwrap();
    verifier.shutdown().await.unwrap();

    // Committed before it is used, as PostgreSQL requires.
    execute(&existing, "ALTER TYPE public.status ADD VALUE 'held' AFTER 'new';").await;
    execute(
        &existing,
        "ALTER TABLE public.task ALTER COLUMN status SET DEFAULT 'held';
         CREATE VIEW public.held_tasks AS SELECT id FROM public.task WHERE status = 'held';",
    )
    .await;
    let desired = capture(&existing).await;
    let catalog = Arc::new(catalog_of(&layout.crate_directory));
    let verifier = start_verifier(&server, catalog.clone(), false).await;
    let generation = MigrationGeneration::prepare(&verifier, &catalog, &layout, desired.clone()).await.unwrap();
    let generated =
        generation.write(&verifier, &catalog, &layout, "hold_tasks", &SchemaDiffOptions::default()).await.unwrap();
    verifier.shutdown().await.unwrap();
    assert_eq!(
        generated.files,
        [
            "migrations/dev/0002_hold_tasks/up.pre.sql",
            "migrations/dev/0002_hold_tasks/up.pre.2.sql",
            "migrations/dev/0002_hold_tasks/down.pre.sql",
        ],
        "{generated}"
    );
    let text = generated.to_string();
    assert!(text.contains("the up SQL is 2 files that commit one after another"), "{text}");
    assert!(text.contains("PASS  after the up SQL the schema is the desired one"), "{text}");
    let folder = layout.development_path().join("0002_hold_tasks");
    let first = fs::read_to_string(folder.join("up.pre.sql")).unwrap();
    let second = fs::read_to_string(folder.join("up.pre.2.sql")).unwrap();
    assert!(first.contains("ALTER TYPE public.status ADD VALUE 'held' AFTER 'new';"), "{first}");
    assert!(!second.contains("ADD VALUE") && second.contains("CREATE VIEW public.held_tasks"), "{second}");

    // The set verifies (crashed between the two files and resumed too,
    // reverted by rebuilding the type) and builds the changed database's
    // schema.
    assert!(text.contains("the down SQL rebuilds the type with its old labels"), "{text}");
    let down = fs::read_to_string(folder.join("down.pre.sql")).unwrap();
    assert!(down.contains("CREATE TYPE public.status AS ENUM ('new', 'done');"), "{down}");
    let after = Arc::new(catalog_of(&layout.crate_directory));
    let verifier = Verifier::builder(after, server.scratch_source())
        .options(server.verification_options(VerificationOptions { crash_checks: true, ..Default::default() }).await)
        .start()
        .await
        .unwrap();
    let report = verifier.run().await.unwrap();
    verifier.shutdown().await.unwrap();
    assert!(!report.has_failures(), "{report}");
    assert!(report.to_string().contains("PASS  crash 0002_hold_tasks at AfterPreFile(1), then resume"), "{report}");
    let comparison = desired.compare(report.built_schema("development").unwrap());
    assert!(comparison.is_identical(), "{}", comparison.summary(10));
}

/// A check of a generated migration that ends in an error (here its session
/// is ended while it commits) still drops every scratch database it made.
#[tokio::test]
async fn a_generated_migration_check_that_errors_drops_its_scratch_databases() {
    use sqlx_schema::verify::{GeneratedSql, GenerationTarget};
    let copy = MigrationsCopy::new("generate_check_errors");
    let catalog = Arc::new(copy.catalog());
    let server = TestServer::start().await;
    let verifier = start_verifier(&server, catalog.clone(), true).await;
    let empty = verifier.empty_schema().await.unwrap();
    let desired = DatabaseSchema::default();
    let target = GenerationTarget { desired: &desired, scope: &[], empty: &empty };
    // A deferred trigger ends the session at commit: the commit itself fails.
    let ends_session = "CREATE TABLE ends_session (x int);
         CREATE FUNCTION ends_session() RETURNS trigger LANGUAGE plpgsql
             AS $$BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NULL; END$$;
         CREATE CONSTRAINT TRIGGER ends_session AFTER INSERT ON ends_session
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION ends_session();
         INSERT INTO ends_session VALUES (1);";
    let result = verifier
        .check_generated_migration(
            catalog.tree().development(),
            &GeneratedSql { up: &[ends_session.to_owned()], down: &[], left_by_hand: false, down_left_by_hand: false },
            &target,
        )
        .await;
    assert!(result.is_err(), "the check should end in an error: {:?}", result.map(|check| check.report.to_string()));
    let mut administration = sqlx::PgConnection::connect_with(&server.administration()).await.unwrap();
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT datname::text FROM pg_database WHERE starts_with(datname, $1) AND datname <> $1 || '_base'",
    )
    .bind(verifier.scratch_database_prefix())
    .fetch_all(&mut administration)
    .await
    .unwrap();
    administration.close().await.unwrap();
    verifier.shutdown().await.unwrap();
    assert!(left.is_empty(), "scratch databases left behind: {left:?}");
}

/// What every scratch database has (the scratch setup) is not part of the
/// generated migration, though the changed database lacks it.
#[tokio::test]
async fn generating_leaves_out_what_every_scratch_database_has() {
    let copy = MigrationsCopy::new("generate_without_setup");
    let catalog = Arc::new(copy.catalog());
    let server = TestServer::start().await;
    let changed = server.create_database("generate_without_setup").await;
    changed.runner().upgrade_to("development").await.unwrap();
    execute(&changed, "ALTER TABLE person ADD COLUMN nickname text;").await;
    let mut options = server.verification_options(VerificationOptions::default()).await;
    let setup = options.scratch_setup_sql.take().unwrap_or_default();
    options.scratch_setup_sql = Some(format!("{setup}\nCREATE TABLE public.scratch_only (id int);"));
    let verifier = Verifier::builder(catalog.clone(), server.scratch_source())
        .options(options)
        .hooks(Arc::new(ExampleVerificationHooks))
        .start()
        .await
        .unwrap();
    let generation =
        MigrationGeneration::prepare(&verifier, &catalog, copy.layout(), capture(&changed).await).await.unwrap();
    let generated =
        generation.write(&verifier, &catalog, copy.layout(), "add_nickname", &SchemaDiffOptions::default()).await;
    verifier.shutdown().await.unwrap();
    let generated = generated.unwrap();
    let up = fs::read_to_string(copy.development_folder().join("0012_add_nickname/up.pre.sql")).unwrap();
    assert!(up.contains("ALTER TABLE public.person ADD COLUMN nickname text;"), "{up}");
    assert!(!up.contains("scratch_only"), "{up}");
    assert!(generated.diff.manual.is_empty(), "{generated}");
}
