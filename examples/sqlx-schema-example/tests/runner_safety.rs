//! Runner edge cases found in code review, on small hand-built catalogs.

mod support;

use std::sync::Arc;

use sqlx_schema::sqlx::{AssertSqlSafe, PgConnection};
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
            embedded: EmbeddedMigrations {
                source: None,
                migrations,
                releases,
                satisfies: &[],
                released_checksums: None,
                squashed: &[],
            },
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
    runner.upgrade().await.unwrap();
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
    Runner::builder(catalog(NEWER, &[]), database.connect_options()).build().unwrap().upgrade().await.unwrap();

    let older = Runner::builder(catalog(OLDER, &[]), database.connect_options()).build().unwrap();
    let refused = older.revert(1).await;
    assert!(
        matches!(refused, Err(Error::Plan(PlanError::MigrationsNotInCatalog { build_knows_none: false, .. }))),
        "{refused:?}"
    );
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
    runner.upgrade().await.unwrap();
    assert_eq!(runner.status().await.unwrap().applied_migrations.len(), 1);
    assert_eq!(database.count("SELECT count(*) FROM migration_event_log WHERE event_number IS NULL").await, 0);
}

#[tokio::test]
async fn a_held_lock_makes_the_run_fail_after_the_lock_timeout_instead_of_hanging() {
    use std::time::{Duration, Instant};

    use sqlx_schema::sqlx::Connection;

    // m_0002 waits a moment before it needs its lock, so a session can
    // connect after the maintenance check and take the lock first.
    const SLOW_ADD: &[SqlFile] =
        &[SqlFile { file_name: "up.pre.sql", sql: "SELECT pg_sleep(1.5); ALTER TABLE counter ADD COLUMN note text;" }];
    static SLOW: &[EmbeddedMigration] =
        &[migration("m_0001_table", CREATE, DROP), migration("m_0002_column", SLOW_ADD, REMOVE)];
    static R2: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["m_0001_table"]),
        ReleaseDefinition::released("R2", Some("R1"), &["m_0002_column"]),
        ReleaseDefinition::development("R2", &[]),
    ];
    let slow_catalog = Arc::new(
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: SLOW,
                releases: R2,
                satisfies: &[],
                released_checksums: None,
                squashed: &[],
            },
            migration_definitions: &[],
        })
        .unwrap(),
    );
    let server = TestServer::start().await;
    let database = server.create_database("runner_safety_lock_timeout").await;
    let runner = Runner::builder(slow_catalog, database.connect_options())
        .lock_timeout(Some(Duration::from_secs(1)))
        .build()
        .unwrap();
    runner.upgrade_to("R1").await.unwrap();

    let started = Instant::now();
    let run = tokio::spawn(async move { runner.upgrade().await });
    // Once m_0002 is sleeping, the check is behind us: connect and lock.
    // (Watched from the administration database, so the watcher is not a
    // session on the target.)
    let mut watcher = PgConnection::connect_with(&server.administration()).await.unwrap();
    while sqlx_schema::sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_stat_activity WHERE query LIKE 'SELECT pg_sleep(1.5)%' AND state = 'active'",
    )
    .fetch_one(&mut watcher)
    .await
    .unwrap()
        == 0
    {
        assert!(!run.is_finished() && started.elapsed() < Duration::from_secs(20), "m_0002 never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    watcher.close().await.unwrap();
    let mut holder = database.connect().await;
    sqlx_schema::sqlx::raw_sql("BEGIN; LOCK TABLE counter IN ACCESS SHARE MODE;").execute(&mut holder).await.unwrap();

    let error = run.await.unwrap().unwrap_err().to_string();
    assert!(started.elapsed() < Duration::from_secs(20), "it waited {:?}", started.elapsed());
    assert!(error.contains("lock timeout"), "{error}");
    holder.close().await.unwrap();
}

#[tokio::test]
async fn state_tables_outside_public_from_version_0_1_are_found() {
    static RELEASES: &[ReleaseDefinition] =
        &[ReleaseDefinition::released("R1", None, &["m_0001_table"]), ReleaseDefinition::development("R1", &[])];
    let server = TestServer::start().await;
    let database = server.create_database("runner_safety_state_elsewhere").await;
    // 0.1 created them unqualified: in the first schema of the search path.
    execute(
        &database,
        "CREATE SCHEMA app; SET search_path = app, public;
         CREATE TABLE app.migration_state (rid uuid PRIMARY KEY, migration_id text NOT NULL UNIQUE,
             checksum bytea NOT NULL, direction text NOT NULL, phase text NOT NULL, checkpoint jsonb);"
            .into(),
    )
    .await
    .unwrap();
    let options = database.connect_options().options([("search_path", "app, public")]);
    let runner = Runner::builder(catalog(RELEASES, &[]), options).build().unwrap();
    let error = runner.upgrade().await.unwrap_err();
    assert!(error.to_string().contains("ALTER TABLE app.migration_state SET SCHEMA public"), "{error}");
    assert!(!runner.status().await.unwrap().untrusted_state_tables.is_empty());
}

/// Run `sql` on its own connection, closed afterwards (the runner refuses
/// while other sessions are connected).
async fn execute(database: &support::TestDatabase, sql: String) -> Result<(), sqlx_schema::sqlx::Error> {
    let mut connection = database.connect().await;
    let result = sqlx_schema::sqlx::raw_sql(AssertSqlSafe(sql)).execute(&mut connection).await.map(|_| ());
    database.close(connection).await;
    result
}

#[tokio::test]
async fn state_tables_prepared_by_another_role_are_refused_for_changes() {
    static RELEASES: &[ReleaseDefinition] =
        &[ReleaseDefinition::released("R1", None, &["m_0001_table"]), ReleaseDefinition::development("R1", &[])];
    let server = TestServer::start().await;
    let database = server.create_database("runner_safety_foreign_state").await;
    let intruder = format!("sqlx_schema_intruder_{}", support::run_id());
    if let Err(error) = execute(&database, format!("CREATE ROLE {intruder}")).await {
        // A test role without CREATEROLE (an existing shared server) cannot set this up.
        eprintln!("skipped: cannot create a role: {error}");
        return;
    }
    // Before PostgreSQL 15 any role may do this in `public`.
    execute(
        &database,
        format!(
            "GRANT CREATE ON SCHEMA public TO {intruder};
             SET ROLE {intruder};
             CREATE TABLE public.migration_state (rid uuid PRIMARY KEY, migration_id text NOT NULL UNIQUE,
                 checksum bytea NOT NULL, direction text NOT NULL, phase text NOT NULL, checkpoint jsonb);
             RESET ROLE;"
        ),
    )
    .await
    .unwrap();

    let runner = Runner::builder(catalog(RELEASES, &[]), database.connect_options()).build().unwrap();
    let error = runner.upgrade().await.unwrap_err();
    assert!(matches!(error, Error::UntrustedStateTables(_)), "{error}");
    assert!(error.to_string().contains("migration_state (owner sqlx_schema_intruder_"), "{error}");
    // Reading is allowed (an application's role does not own the tables), with a warning.
    let status = runner.status().await.unwrap();
    assert!(status.untrusted_state_tables.iter().any(|problem| problem.contains("is owned by another role")));
    assert!(!database.has_table("migration_event_log").await, "nothing was created");

    // Owned by the runner's role, but with a rule that would run on every write.
    execute(&database, format!("DROP TABLE public.migration_state; DROP OWNED BY {intruder}; DROP ROLE {intruder};"))
        .await
        .unwrap();
    runner.upgrade().await.unwrap();
    execute(&database, "CREATE RULE log_copy AS ON INSERT TO public.migration_event_log DO ALSO NOTIFY copied".into())
        .await
        .unwrap();
    let error = runner.upgrade().await.unwrap_err();
    assert!(error.to_string().contains("migration_event_log (owner"), "{error}");
    assert!(error.to_string().contains("has triggers or rules"), "{error}");
    let status = runner.status().await.unwrap().to_string();
    assert!(status.contains("warning:   state table migration_event_log"), "{status}");
}
