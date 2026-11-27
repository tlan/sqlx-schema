//! Runner edge cases found in code review, on small hand-built catalogs.

mod support;

use std::sync::Arc;

use sqlx_schema::sqlx::PgConnection;
use sqlx_schema::{
    CatalogDefinition, DirectionFiles, EmbeddedMigration, EmbeddedMigrations, Error, MigrationCatalog, MigrationCode,
    MigrationCodeResult, MigrationContext, MigrationDefinition, PlanError, ReleaseDefinition, Runner, SqlFile,
    async_trait,
};
use support::TestServer;

const CREATE: &[SqlFile] = &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE counter (value int);" }];
const DROP: &[SqlFile] = &[SqlFile { file_name: "down.pre.sql", sql: "DROP TABLE counter;" }];
const ADD: &[SqlFile] = &[SqlFile { file_name: "up.pre.sql", sql: "ALTER TABLE counter ADD COLUMN note text;" }];
const REMOVE: &[SqlFile] = &[SqlFile { file_name: "down.pre.sql", sql: "ALTER TABLE counter DROP COLUMN note;" }];

const fn migration(id: &'static str, up: &'static [SqlFile], down: &'static [SqlFile]) -> EmbeddedMigration {
    EmbeddedMigration {
        id,
        up: DirectionFiles { pre: up, post: &[], abort: None },
        down: DirectionFiles { pre: down, post: &[], abort: None },
        depends_on: &[],
        copy_of: None,
    }
}

static BOTH: &[EmbeddedMigration] = &[migration("m_0001_table", CREATE, DROP), migration("m_0002_column", ADD, REMOVE)];

fn catalog(
    releases: &'static [ReleaseDefinition],
    definitions: &'static [MigrationDefinition],
) -> Arc<MigrationCatalog> {
    let migrations: &'static [EmbeddedMigration] =
        if releases.iter().any(|release| release.migrations.contains(&"m_0002_column")) { BOTH } else { &BOTH[..1] };
    Arc::new(
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations { source_directory: "", migrations, releases, satisfies: &[] },
            migration_definitions: definitions,
        })
        .unwrap(),
    )
}

/// Code that saves a checkpoint, as batched code does, while running in
/// the migration's single transaction.
struct SavesCheckpoint;

#[async_trait]
impl MigrationCode for SavesCheckpoint {
    async fn up(&self, connection: &mut PgConnection, context: &MigrationContext) -> MigrationCodeResult {
        sqlx_schema::sqlx::query("INSERT INTO counter VALUES (1)").execute(&mut *connection).await?;
        context.save_checkpoint(connection, &1_u32).await
    }
}

#[tokio::test]
async fn single_transaction_code_can_save_a_checkpoint_on_a_fresh_database() {
    static RELEASES: &[ReleaseDefinition] =
        &[ReleaseDefinition::released("R1", None, &["m_0001_table"]), ReleaseDefinition::development("R1", &[])];
    static DEFINITIONS: &[MigrationDefinition] = &[MigrationDefinition {
        code: Some(|| Box::new(SavesCheckpoint)),
        ..MigrationDefinition::defaults("m_0001_table")
    }];
    let server = TestServer::start().await;
    let database = server.create_database("runner_safety_checkpoint").await;
    let runner = Runner::builder(catalog(RELEASES, DEFINITIONS), database.connect_options()).build().unwrap();
    runner.upgrade(None).await.unwrap();
    assert_eq!(database.count("SELECT count(*) FROM counter").await, 1);
    let checkpoint = database.count("SELECT count(*) FROM migration_state WHERE checkpoint IS NOT NULL").await;
    assert_eq!(checkpoint, 0, "a completed migration keeps no checkpoint");
}

#[tokio::test]
async fn revert_with_an_older_binary_refuses_instead_of_skipping_newer_migrations() {
    static NEWER: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["m_0001_table"]),
        ReleaseDefinition::released("R2", Some("R1"), &["m_0002_column"]),
        ReleaseDefinition::development("R2", &[]),
    ];
    static OLDER: &[ReleaseDefinition] =
        &[ReleaseDefinition::released("R1", None, &["m_0001_table"]), ReleaseDefinition::development("R1", &[])];
    let server = TestServer::start().await;
    let database = server.create_database("runner_safety_revert").await;
    Runner::builder(catalog(NEWER, &[]), database.connect_options()).build().unwrap().upgrade(None).await.unwrap();

    let older = Runner::builder(catalog(OLDER, &[]), database.connect_options()).build().unwrap();
    let refused = older.revert(1).await;
    assert!(matches!(refused, Err(Error::Plan(PlanError::MigrationsNotInCatalog(_)))), "{refused:?}");
    assert!(database.has_table("counter").await, "m_0001 was not reverted underneath m_0002");
}

#[tokio::test]
async fn bookkeeping_tables_from_before_event_number_are_upgraded() {
    static RELEASES: &[ReleaseDefinition] =
        &[ReleaseDefinition::released("R1", None, &["m_0001_table"]), ReleaseDefinition::development("R1", &[])];
    let server = TestServer::start().await;
    let database = server.create_database("runner_safety_old_event_log").await;
    // The event log as an earlier version created it: no event_number.
    let mut connection = database.connect().await;
    sqlx_schema::sqlx::raw_sql(
        "CREATE TABLE migration_event_log (
             rid uuid PRIMARY KEY, migration_id text NOT NULL, direction text NOT NULL,
             event text NOT NULL, detail text
         );",
    )
    .execute(&mut connection)
    .await
    .unwrap();
    database.close(connection).await;

    let runner = Runner::builder(catalog(RELEASES, &[]), database.connect_options()).build().unwrap();
    runner.upgrade(None).await.unwrap();
    assert_eq!(runner.status().await.unwrap().applied_migrations.len(), 1);
    assert_eq!(database.count("SELECT count(*) FROM migration_event_log WHERE event_number IS NULL").await, 0);
}

#[tokio::test]
async fn a_held_lock_makes_the_run_fail_after_the_lock_timeout_instead_of_hanging() {
    use std::time::{Duration, Instant};

    use sqlx_schema::sqlx::Connection;

    static R1: &[ReleaseDefinition] =
        &[ReleaseDefinition::released("R1", None, &["m_0001_table"]), ReleaseDefinition::development("R1", &[])];
    static R2: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["m_0001_table"]),
        ReleaseDefinition::released("R2", Some("R1"), &["m_0002_column"]),
        ReleaseDefinition::development("R2", &[]),
    ];
    let server = TestServer::start().await;
    let database = server.create_database("runner_safety_lock_timeout").await;
    Runner::builder(catalog(R1, &[]), database.connect_options()).build().unwrap().upgrade(None).await.unwrap();

    // A session that connected after the maintenance check (here under the
    // runner's application name, which the check ignores) holds a lock.
    let holder_options = database.connect_options().application_name(sqlx_schema::RUNNER_APPLICATION_NAME);
    let mut holder = PgConnection::connect_with(&holder_options).await.unwrap();
    sqlx_schema::sqlx::raw_sql("BEGIN; LOCK TABLE counter IN ACCESS SHARE MODE;").execute(&mut holder).await.unwrap();

    let runner = Runner::builder(catalog(R2, &[]), database.connect_options())
        .lock_timeout(Some(Duration::from_secs(1)))
        .build()
        .unwrap();
    let started = Instant::now();
    let error = runner.upgrade(None).await.unwrap_err().to_string();
    assert!(started.elapsed() < Duration::from_secs(20), "it waited {:?}", started.elapsed());
    assert!(error.contains("lock timeout"), "{error}");

    holder.close().await.unwrap();
}
