//! Runner edge cases found in code review, on small hand-built catalogs.

mod support;

use std::sync::Arc;

use sqlx_schema::sqlx::{AssertSqlSafe, PgConnection};
use sqlx_schema::{
    CatalogDefinition, DirectionFiles, EmbeddedMigration, EmbeddedMigrations, Error, ExecutionMode, MigrationCatalog,
    MigrationCode, MigrationCodeResult, MigrationContext, MigrationDefinition, PlanError, ReleaseDefinition, Runner,
    SqlFile, async_trait,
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

/// Each numbered SQL file commits on its own: a label added to an enum in
/// `up.pre.sql` can be used in `up.pre.2.sql`, which PostgreSQL refuses in
/// the transaction that adds it. A crash between two files is resumed with
/// the next file, also in a migration that runs in one transaction; with
/// post files committed, an abortable migration is resumed, not aborted.
#[tokio::test]
async fn numbered_files_commit_one_after_another_and_resume_after_a_crash() {
    use sqlx_schema::{Direction, ExecutionMode, FaultInjector, FaultPoint, MigrationId, Phase};
    const fn migrations(abort: Option<SqlFile>) -> [EmbeddedMigration; 2] {
        [
            migration(
                "m_0001_mood",
                &[SqlFile {
                    file_name: "up.pre.sql",
                    sql: "CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE log (m mood);",
                }],
                &[],
            ),
            EmbeddedMigration {
                id: "m_0002_ok",
                up: DirectionFiles {
                    pre: &[
                        SqlFile { file_name: "up.pre.sql", sql: "ALTER TYPE mood ADD VALUE 'ok';" },
                        SqlFile { file_name: "up.pre.2.sql", sql: "INSERT INTO log VALUES ('ok');" },
                    ],
                    post: &[
                        SqlFile { file_name: "up.post.sql", sql: "INSERT INTO log VALUES ('ok');" },
                        SqlFile { file_name: "up.post.2.sql", sql: "INSERT INTO log VALUES ('sad');" },
                    ],
                    abort,
                },
                down: DirectionFiles::EMPTY,
                depends_on: &[],
                copy_of: None,
            },
        ]
    }
    static RELEASES: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["m_0001_mood", "m_0002_ok"]),
        ReleaseDefinition::development("R1", &[]),
    ];
    static SINGLE: [EmbeddedMigration; 2] = migrations(None);
    static WITH_ABORT: [EmbeddedMigration; 2] =
        migrations(Some(SqlFile { file_name: "up.abort.sql", sql: "DELETE FROM log;" }));
    let catalog = |migrations: &'static [EmbeddedMigration], definitions: &'static [MigrationDefinition]| {
        Arc::new(
            MigrationCatalog::build(CatalogDefinition {
                embedded: EmbeddedMigrations {
                    source: None,
                    migrations,
                    releases: RELEASES,
                    satisfies: &[],
                    released_checksums: None,
                    squashed: &[],
                },
                migration_definitions: definitions,
            })
            .unwrap(),
        )
    };
    let server = TestServer::start().await;
    let ok = MigrationId::new("m_0002_ok");

    // In one transaction (no code file): crash after the first file, resume.
    let database = server.create_database("runner_numbered_single").await;
    let single = catalog(&SINGLE, &[]);
    let crashing = Runner::builder(single.clone(), database.connect_options())
        .fault_injector(Arc::new(FaultInjector::fail_at(ok, Direction::Up, FaultPoint::AfterPreFile(1))))
        .build()
        .unwrap();
    assert!(crashing.upgrade().await.is_err());
    let runner = Runner::builder(single.clone(), database.connect_options()).build().unwrap();
    let half_done = runner.status().await.unwrap().half_done.expect("half-done after the crash");
    assert_eq!(half_done.phase, Phase::PreFile(1));
    assert!(half_done.can_resume && !half_done.can_abort, "{half_done}");
    assert_eq!(database.count("SELECT count(*) FROM log").await, 0);
    runner.resume().await.unwrap();
    assert_eq!(database.count("SELECT count(*) FROM log WHERE m = 'ok'").await, 2);
    assert_eq!(database.count("SELECT count(*) FROM log").await, 3);
    let events = database.count("SELECT count(*) FROM migration_event_log WHERE event = 'file_done'").await;
    assert_eq!(events, 2, "up.pre.sql and, with the code's transaction, up.post.sql");

    // Phased and abortable: after a post file committed, only resume.
    static PHASED: &[MigrationDefinition] = &[MigrationDefinition {
        up: ExecutionMode::Phased { resumable: false, abortable: true },
        code_source: Some("// phased"),
        ..MigrationDefinition::defaults("m_0002_ok")
    }];
    let database = server.create_database("runner_numbered_phased").await;
    let phased = catalog(&WITH_ABORT, PHASED);
    let crashing = Runner::builder(phased.clone(), database.connect_options())
        .fault_injector(Arc::new(FaultInjector::fail_at(ok, Direction::Up, FaultPoint::AfterPostFile(1))))
        .build()
        .unwrap();
    assert!(crashing.upgrade().await.is_err());
    let runner = Runner::builder(phased, database.connect_options()).build().unwrap();
    let half_done = runner.status().await.unwrap().half_done.expect("half-done after the crash");
    assert_eq!(half_done.phase, Phase::PostFile(1));
    assert!(half_done.can_resume && !half_done.can_abort, "{half_done}");
    assert!(runner.abort().await.is_err());
    runner.resume().await.unwrap();
    assert_eq!(database.count("SELECT count(*) FROM log").await, 3);
}

/// `CREATE INDEX CONCURRENTLY` runs outside a transaction. A failed build
/// leaves an invalid index and the migration half-done; once the data is
/// fixed, resume drops the invalid index and builds it again. A crash after
/// the build, before it is recorded, resumes without building it twice.
#[tokio::test]
async fn an_index_built_concurrently_is_repaired_or_skipped_on_resume() {
    use sqlx_schema::{Direction, FaultInjector, FaultPoint, MigrationId, Phase};
    const fn migrations(rows: &'static [SqlFile]) -> [EmbeddedMigration; 2] {
        [
            migration("m_0001_item", rows, &[]),
            migration(
                "m_0002_unique",
                &[SqlFile {
                    file_name: "up.pre.sql",
                    sql: "CREATE UNIQUE INDEX CONCURRENTLY item_code ON item (code);",
                }],
                &[],
            ),
        ]
    }
    static DUPLICATES: [EmbeddedMigration; 2] = migrations(&[SqlFile {
        file_name: "up.pre.sql",
        sql: "CREATE TABLE item (code int); INSERT INTO item VALUES (1), (1);",
    }]);
    static DISTINCT: [EmbeddedMigration; 2] = migrations(&[SqlFile {
        file_name: "up.pre.sql",
        sql: "CREATE TABLE item (code int); INSERT INTO item VALUES (1), (2);",
    }]);
    static RELEASES: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["m_0001_item", "m_0002_unique"]),
        ReleaseDefinition::development("R1", &[]),
    ];
    let catalog = |migrations: &'static [EmbeddedMigration]| {
        Arc::new(
            MigrationCatalog::build(CatalogDefinition {
                embedded: EmbeddedMigrations {
                    source: None,
                    migrations,
                    releases: RELEASES,
                    satisfies: &[],
                    released_checksums: None,
                    squashed: &[],
                },
                migration_definitions: &[],
            })
            .unwrap(),
        )
    };
    let server = TestServer::start().await;
    let indexes = "SELECT count(*) FROM pg_index WHERE indexrelid = 'item_code'::regclass";
    let valid_indexes = "SELECT count(*) FROM pg_index WHERE indexrelid = 'item_code'::regclass AND indisvalid";

    let database = server.create_database("runner_concurrent_index").await;
    let runner = Runner::builder(catalog(&DUPLICATES), database.connect_options()).build().unwrap();
    let failed = runner.upgrade().await.unwrap_err().to_string();
    assert!(failed.contains("could not create unique index"), "{failed}");
    let half_done = runner.status().await.unwrap().half_done.expect("half-done after the failed build");
    assert_eq!(half_done.phase, Phase::PreFile(0));
    assert!(half_done.can_resume, "{half_done}");
    assert_eq!((database.count(indexes).await, database.count(valid_indexes).await), (1, 0), "an invalid index");
    let fixed = "WITH gone AS (DELETE FROM item WHERE ctid = (SELECT max(ctid) FROM item) RETURNING 1) \
                 SELECT count(*) FROM gone";
    assert_eq!(database.count(fixed).await, 1);
    runner.resume().await.unwrap();
    assert_eq!((database.count(indexes).await, database.count(valid_indexes).await), (1, 1));
    assert!(runner.status().await.unwrap().half_done.is_none());

    let database = server.create_database("runner_concurrent_index_unrecorded").await;
    let crashing = Runner::builder(catalog(&DISTINCT), database.connect_options())
        .fault_injector(Arc::new(FaultInjector::fail_at(
            MigrationId::new("m_0002_unique"),
            Direction::Up,
            FaultPoint::UnrecordedPreFile(1),
        )))
        .build()
        .unwrap();
    assert!(crashing.upgrade().await.is_err());
    assert_eq!(database.count(valid_indexes).await, 1, "built before the crash");
    let runner = Runner::builder(catalog(&DISTINCT), database.connect_options()).build().unwrap();
    runner.resume().await.unwrap();
    assert_eq!(database.count(indexes).await, 1);
    assert!(runner.status().await.unwrap().half_done.is_none());

    // In one transaction's mode the file commits on its own before the
    // (empty) code transaction; a crash between them resumes from there.
    let database = server.create_database("runner_concurrent_index_recorded").await;
    let crashing = Runner::builder(catalog(&DISTINCT), database.connect_options())
        .fault_injector(Arc::new(FaultInjector::fail_at(
            MigrationId::new("m_0002_unique"),
            Direction::Up,
            FaultPoint::AfterPreFile(1),
        )))
        .build()
        .unwrap();
    assert!(crashing.upgrade().await.is_err());
    let half_done = crashing.status().await.unwrap().half_done.expect("half-done after the crash");
    assert_eq!(half_done.phase, Phase::PreFile(1));
    let runner = Runner::builder(catalog(&DISTINCT), database.connect_options()).build().unwrap();
    runner.resume().await.unwrap();
    assert_eq!(database.count(valid_indexes).await, 1);
    assert!(runner.status().await.unwrap().half_done.is_none());

    // An index of the same name on another table is not the migration's:
    // a valid one is not taken for the built index, an invalid one is not
    // dropped; the statement fails again until the name is free.
    for (name, setup) in [
        (
            "runner_concurrent_index_name_valid",
            &["CREATE TABLE other (code int)", "CREATE INDEX item_code ON other (code)"][..],
        ),
        (
            "runner_concurrent_index_name_invalid",
            &[
                "CREATE TABLE other (code int)",
                "INSERT INTO other VALUES (1), (1)",
                "CREATE UNIQUE INDEX CONCURRENTLY item_code ON other (code)",
            ][..],
        ),
    ] {
        let database = server.create_database(name).await;
        let mut connection = database.connect().await;
        for statement in setup {
            let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(*statement)).execute(&mut connection).await;
        }
        database.close(connection).await;
        let others = "SELECT count(*) FROM pg_index WHERE indrelid = 'other'::regclass";
        assert_eq!(database.count(others).await, 1, "{name}");
        let runner = Runner::builder(catalog(&DISTINCT), database.connect_options()).build().unwrap();
        let failed = runner.upgrade().await.unwrap_err().to_string();
        assert!(failed.contains("already exists"), "{name}: {failed}");
        let failed = runner.resume().await.unwrap_err().to_string();
        assert!(failed.contains("already exists"), "{name}: {failed}");
        assert_eq!(database.count(others).await, 1, "{name}: the other table's index is kept");
        assert_eq!(database.count("SELECT count(*) FROM pg_index WHERE indrelid = 'item'::regclass").await, 0);
        assert!(runner.status().await.unwrap().half_done.is_some(), "{name}");
    }

    // verify crashes it there too, and the resume gives the uninterrupted result.
    let options = sqlx_schema::verify::VerificationOptions { crash_checks: true, ..Default::default() };
    let verifier = sqlx_schema::verify::Verifier::builder(catalog(&DISTINCT), server.scratch_source())
        .options(server.verification_options(options).await)
        .start()
        .await
        .unwrap();
    let report = verifier.run().await.unwrap();
    verifier.shutdown().await.unwrap();
    assert!(!report.has_failures(), "{report}");
    assert!(report.to_string().contains("PASS  crash m_0002_unique at UnrecordedPreFile(1), then resume"), "{report}");
    assert!(report.to_string().contains("PASS  crash m_0002_unique at AfterPreFile(1), then resume"), "{report}");
}

/// Before a statement that runs outside a transaction, what a repair could
/// not tell apart from its own leftovers is refused: an invalid index of
/// the name on the table (which `IF NOT EXISTS` would take for built) and
/// leftovers of an earlier reindex. On PostgreSQL 13 a concurrent detach
/// fails with PostgreSQL's own error.
#[tokio::test]
async fn statements_outside_a_transaction_refuse_leftovers_they_did_not_make() {
    static MIGRATIONS: [EmbeddedMigration; 4] = [
        migration(
            "m_0001_item",
            &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE IF NOT EXISTS item (code int);" }],
            &[],
        ),
        migration(
            "m_0002_index",
            &[SqlFile {
                file_name: "up.pre.sql",
                sql: "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS item_code ON item (code);",
            }],
            &[],
        ),
        migration(
            "m_0003_reindex",
            &[SqlFile { file_name: "up.pre.sql", sql: "REINDEX TABLE CONCURRENTLY item;" }],
            &[],
        ),
        migration(
            "m_0004_detach",
            &[
                SqlFile {
                    file_name: "up.pre.sql",
                    sql: "CREATE TABLE measure (at int) PARTITION BY RANGE (at);
                      CREATE TABLE measure_1 PARTITION OF measure FOR VALUES FROM (0) TO (10);",
                },
                SqlFile {
                    file_name: "up.pre.2.sql",
                    sql: "ALTER TABLE measure DETACH PARTITION measure_1 CONCURRENTLY;",
                },
            ],
            &[],
        ),
    ];
    static RELEASES: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["m_0001_item", "m_0002_index", "m_0003_reindex", "m_0004_detach"]),
        ReleaseDefinition::development("R1", &[]),
    ];
    let catalog = Arc::new(
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: &MIGRATIONS,
                releases: RELEASES,
                satisfies: &[],
                released_checksums: None,
                squashed: &[],
            },
            migration_definitions: &[],
        })
        .unwrap(),
    );
    let server = TestServer::start().await;
    let database = server.create_database("runner_precheck_leftovers").await;
    let execute = |statements: &'static [&'static str]| {
        let database = &database;
        async move {
            let mut connection = database.connect().await;
            for statement in statements {
                let _ = sqlx::raw_sql(*statement).execute(&mut connection).await;
            }
            database.close(connection).await;
        }
    };
    // A failed build left an invalid item_code before the migration ran.
    execute(&[
        "CREATE TABLE item (code int)",
        "INSERT INTO item VALUES (1), (1)",
        "CREATE UNIQUE INDEX CONCURRENTLY item_code ON item (code)",
        "DELETE FROM item",
    ])
    .await;
    let runner = Runner::builder(catalog.clone(), database.connect_options()).build().unwrap();
    let refused = runner.upgrade().await.unwrap_err().to_string();
    assert!(refused.contains("an invalid index item_code is already on"), "{refused}");
    let invalid = "SELECT count(*) FROM pg_index WHERE indexrelid = 'item_code'::regclass AND NOT indisvalid";
    assert_eq!(database.count(invalid).await, 1, "kept, not taken for built");

    // Dropped, the index builds; then an earlier reindex's leftover is refused.
    execute(&[
        "DROP INDEX item_code",
        "INSERT INTO item VALUES (2), (2)",
        "CREATE UNIQUE INDEX CONCURRENTLY item_code_ccnew ON item (code)",
        "DELETE FROM item WHERE code = 2",
    ])
    .await;
    let refused = runner.upgrade().await.unwrap_err().to_string();
    assert!(refused.contains("left by an earlier REINDEX CONCURRENTLY"), "{refused}");
    assert_eq!(database.count("SELECT count(*) FROM pg_class WHERE relname = 'item_code_ccnew'").await, 1);
    execute(&["DROP INDEX item_code_ccnew"]).await;

    let detached = runner.upgrade().await;
    if server.major_version().await < 14 {
        let failed = detached.unwrap_err().to_string();
        assert!(failed.contains("syntax error"), "{failed}");
    } else {
        detached.unwrap();
    }
}

/// A session-level `SET search_path` in one file reaches neither the next
/// file nor the next migration, so a first run and a resume (a new session)
/// resolve names the same way.
#[tokio::test]
async fn a_session_search_path_does_not_reach_the_next_file() {
    use sqlx_schema::{Direction, FaultInjector, FaultPoint, MigrationId};
    static MIGRATIONS: [EmbeddedMigration; 2] = [
        migration(
            "m_0001_schema",
            &[
                SqlFile {
                    file_name: "up.pre.sql",
                    sql: "CREATE SCHEMA app; SET search_path = app; CREATE TABLE first (x int);",
                },
                SqlFile { file_name: "up.pre.2.sql", sql: "CREATE TABLE second (x int);" },
            ],
            &[],
        ),
        migration("m_0002_next", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE third (x int);" }], &[]),
    ];
    static RELEASES: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["m_0001_schema", "m_0002_next"]),
        ReleaseDefinition::development("R1", &[]),
    ];
    let catalog = Arc::new(
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: &MIGRATIONS,
                releases: RELEASES,
                satisfies: &[],
                released_checksums: None,
                squashed: &[],
            },
            migration_definitions: &[],
        })
        .unwrap(),
    );
    let server = TestServer::start().await;
    let in_public = "SELECT count(*) FROM pg_tables WHERE schemaname = 'public' AND tablename IN ('second', 'third')";
    let first_in_app = "SELECT count(*) FROM pg_tables WHERE schemaname = 'app' AND tablename = 'first'";

    let database = server.create_database("runner_session_search_path").await;
    Runner::builder(catalog.clone(), database.connect_options()).build().unwrap().upgrade().await.unwrap();
    assert_eq!((database.count(first_in_app).await, database.count(in_public).await), (1, 2));

    let database = server.create_database("runner_session_search_path_resumed").await;
    let crashing = Runner::builder(catalog.clone(), database.connect_options())
        .fault_injector(Arc::new(FaultInjector::fail_at(
            MigrationId::new("m_0001_schema"),
            Direction::Up,
            FaultPoint::AfterPreFile(1),
        )))
        .build()
        .unwrap();
    assert!(crashing.upgrade().await.is_err());
    let runner = Runner::builder(catalog, database.connect_options()).build().unwrap();
    runner.resume().await.unwrap();
    runner.upgrade().await.unwrap();
    assert_eq!((database.count(first_in_app).await, database.count(in_public).await), (1, 2));
}

/// On partitioned tables (PostgreSQL 14+): a detach that fails because the
/// table is not a partition of that parent is not recorded as done on
/// resume, and the `_ccnew` leftovers of an interrupted `REINDEX TABLE
/// CONCURRENTLY` on its partitions are dropped before it runs again.
#[tokio::test]
async fn partitioned_tables_are_repaired_only_after_their_statement_started() {
    use sqlx_schema::{Direction, FaultInjector, FaultPoint, MigrationId};
    static MIGRATIONS: [EmbeddedMigration; 3] = [
        migration(
            "m_0001_tables",
            &[SqlFile {
                file_name: "up.pre.sql",
                sql: "CREATE TABLE measure (at int, value int) PARTITION BY RANGE (at);
                      CREATE TABLE other_measure (at int, value int) PARTITION BY RANGE (at);
                      CREATE TABLE measure_1 PARTITION OF measure FOR VALUES FROM (0) TO (10);
                      CREATE INDEX measure_value ON measure (value);",
            }],
            &[],
        ),
        migration(
            "m_0002_reindex",
            &[SqlFile { file_name: "up.pre.sql", sql: "REINDEX TABLE CONCURRENTLY measure;" }],
            &[],
        ),
        migration(
            "m_0003_detach",
            &[SqlFile {
                file_name: "up.pre.sql",
                sql: "ALTER TABLE other_measure DETACH PARTITION measure_1 CONCURRENTLY;",
            }],
            &[],
        ),
    ];
    static RELEASES: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["m_0001_tables", "m_0002_reindex", "m_0003_detach"]),
        ReleaseDefinition::development("R1", &[]),
    ];
    let catalog = Arc::new(
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: &MIGRATIONS,
                releases: RELEASES,
                satisfies: &[],
                released_checksums: None,
                squashed: &[],
            },
            migration_definitions: &[],
        })
        .unwrap(),
    );
    let server = TestServer::start().await;
    if server.major_version().await < 14 {
        return;
    }
    let database = server.create_database("runner_partitions").await;
    let crashing = Runner::builder(catalog.clone(), database.connect_options())
        .fault_injector(Arc::new(FaultInjector::fail_at(
            MigrationId::new("m_0002_reindex"),
            Direction::Up,
            FaultPoint::UnrecordedPreFile(1),
        )))
        .build()
        .unwrap();
    assert!(crashing.upgrade().await.is_err());
    // What an interrupted reindex leaves on a partition: an invalid `_ccnew` index.
    let mut connection = database.connect().await;
    for statement in [
        "INSERT INTO measure VALUES (1, 1), (2, 1)",
        "CREATE UNIQUE INDEX CONCURRENTLY measure_1_value_idx_ccnew ON measure_1 (value)",
    ] {
        let _ = sqlx::raw_sql(statement).execute(&mut connection).await;
    }
    database.close(connection).await;
    let leftovers = "SELECT count(*) FROM pg_class WHERE relname = 'measure_1_value_idx_ccnew'";
    assert_eq!(database.count(leftovers).await, 1);

    let runner = Runner::builder(catalog, database.connect_options()).build().unwrap();
    runner.resume().await.unwrap();
    assert_eq!(database.count(leftovers).await, 0, "the leftover on the partition is dropped");
    // The detach names the wrong parent and fails on every attempt instead
    // of being recorded as done.
    let failed = runner.upgrade().await.unwrap_err().to_string();
    assert!(failed.contains("is not a partition of"), "{failed}");
    let half_done = runner.status().await.unwrap().half_done.expect("the detach is half-done");
    assert_eq!(half_done.migration.as_str(), "m_0003_detach");
    let failed = runner.resume().await.unwrap_err().to_string();
    assert!(failed.contains("is not a partition of"), "{failed}");
    assert!(runner.status().await.unwrap().half_done.is_some());
}

/// Files of a migration that builds, rebuilds and drops indexes outside a
/// transaction, phased and abortable both ways, with abort files that
/// handle any number of their pre files done.
mod outside_statements {
    use sqlx_schema::{
        DirectionFiles, EmbeddedMigration, ExecutionMode, MigrationDefinition, ReleaseDefinition, SqlFile,
    };

    const PHASED: ExecutionMode = ExecutionMode::Phased { resumable: true, abortable: true };

    pub static MIGRATIONS: [EmbeddedMigration; 3] = [
        EmbeddedMigration {
            id: "m_0001_item",
            up: DirectionFiles {
                pre: &[SqlFile {
                    file_name: "up.pre.sql",
                    sql: "CREATE TABLE item (code int, note text);
                          INSERT INTO item VALUES (1, 'a'), (2, 'b');
                          CREATE INDEX item_note ON item (note);
                          CREATE TABLE measure (at int) PARTITION BY RANGE (at);
                          CREATE TABLE measure_1 PARTITION OF measure FOR VALUES FROM (0) TO (10);
                          CREATE INDEX measure_at ON measure (at);",
                }],
                post: &[],
                abort: None,
            },
            down: DirectionFiles {
                pre: &[SqlFile { file_name: "down.pre.sql", sql: "DROP TABLE item; DROP TABLE measure;" }],
                post: &[],
                abort: None,
            },
            depends_on: &[],
            copy_of: None,
        },
        EmbeddedMigration {
            id: "m_0002_indexes",
            up: DirectionFiles {
                pre: &[
                    SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE extra (x int);" },
                    SqlFile {
                        file_name: "up.pre.2.sql",
                        sql: "CREATE UNIQUE INDEX CONCURRENTLY item_code ON item (code);",
                    },
                    SqlFile { file_name: "up.pre.3.sql", sql: "REINDEX INDEX CONCURRENTLY item_note;" },
                    SqlFile { file_name: "up.pre.4.sql", sql: "DROP INDEX CONCURRENTLY item_note;" },
                ],
                post: &[SqlFile {
                    file_name: "up.post.sql",
                    sql: "CREATE INDEX CONCURRENTLY item_both ON item (code, note);",
                }],
                abort: Some(SqlFile {
                    file_name: "up.abort.sql",
                    sql: "DROP INDEX IF EXISTS item_code; DROP TABLE IF EXISTS extra;
                          CREATE INDEX IF NOT EXISTS item_note ON item (note);",
                }),
            },
            down: DirectionFiles {
                pre: &[
                    SqlFile { file_name: "down.pre.sql", sql: "DROP INDEX CONCURRENTLY item_both;" },
                    SqlFile { file_name: "down.pre.2.sql", sql: "DROP INDEX CONCURRENTLY item_code;" },
                    SqlFile { file_name: "down.pre.3.sql", sql: "CREATE INDEX CONCURRENTLY item_note ON item (note);" },
                    SqlFile { file_name: "down.pre.4.sql", sql: "DROP TABLE extra;" },
                ],
                post: &[],
                abort: Some(SqlFile {
                    file_name: "down.abort.sql",
                    sql: "CREATE TABLE IF NOT EXISTS extra (x int); DROP INDEX IF EXISTS item_note;
                          CREATE UNIQUE INDEX IF NOT EXISTS item_code ON item (code);
                          CREATE INDEX IF NOT EXISTS item_both ON item (code, note);",
                }),
            },
            depends_on: &[],
            copy_of: None,
        },
        EmbeddedMigration {
            id: "m_0003_detach",
            up: DirectionFiles {
                pre: &[
                    // PostgreSQL 14+ refuses a transaction for a plain REINDEX
                    // of a partitioned table.
                    SqlFile { file_name: "up.pre.sql", sql: "REINDEX TABLE measure;" },
                    SqlFile {
                        file_name: "up.pre.2.sql",
                        sql: "ALTER TABLE measure DETACH PARTITION measure_1 CONCURRENTLY;",
                    },
                ],
                post: &[],
                abort: Some(SqlFile {
                    file_name: "up.abort.sql",
                    sql: "DO $$ BEGIN
                            IF NOT EXISTS (SELECT FROM pg_inherits WHERE inhrelid = 'measure_1'::regclass) THEN
                              ALTER TABLE measure ATTACH PARTITION measure_1 FOR VALUES FROM (0) TO (10);
                            END IF;
                          END $$;
                          -- The concurrent detach adds the partition constraint as a check.
                          ALTER TABLE measure_1 DROP CONSTRAINT IF EXISTS measure_1_at_check;",
                }),
            },
            down: DirectionFiles {
                pre: &[SqlFile {
                    file_name: "down.pre.sql",
                    sql: "ALTER TABLE measure ATTACH PARTITION measure_1 FOR VALUES FROM (0) TO (10);
                          ALTER TABLE measure_1 DROP CONSTRAINT measure_1_at_check;",
                }],
                post: &[],
                abort: None,
            },
            depends_on: &[],
            copy_of: None,
        },
    ];
    pub static DEFINITIONS: &[MigrationDefinition] = &[
        MigrationDefinition { up: PHASED, down: PHASED, ..MigrationDefinition::defaults("m_0002_indexes") },
        MigrationDefinition { up: PHASED, ..MigrationDefinition::defaults("m_0003_detach") },
    ];
    /// Without the detach, which PostgreSQL 13 does not have.
    pub static INDEXES: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["m_0001_item", "m_0002_indexes"]),
        ReleaseDefinition::development("R1", &[]),
    ];
    pub static ALL: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["m_0001_item", "m_0002_indexes", "m_0003_detach"]),
        ReleaseDefinition::development("R1", &[]),
    ];
}

fn outside_statements_catalog(with_detach: bool) -> Arc<MigrationCatalog> {
    let (migrations, releases): (&'static [EmbeddedMigration], _) = if with_detach {
        (&outside_statements::MIGRATIONS, outside_statements::ALL)
    } else {
        (&outside_statements::MIGRATIONS[..2], outside_statements::INDEXES)
    };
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
            migration_definitions: if with_detach {
                outside_statements::DEFINITIONS
            } else {
                &outside_statements::DEFINITIONS[..1]
            },
        })
        .unwrap(),
    )
}

/// verify interrupts each statement that runs outside a transaction
/// partway (a second session's lock holds it after its first commit) and
/// crashes right after the run recorded that it starts it, up and down:
/// resume gives the uninterrupted result and abort the state before, with
/// no invalid index or pending detach left. Abort is not offered once a
/// post file's statement started.
#[tokio::test]
async fn verify_interrupts_statements_outside_a_transaction_partway() {
    let server = TestServer::start().await;
    let with_detach = server.major_version().await >= 14;
    let options = sqlx_schema::verify::VerificationOptions { crash_checks: true, ..Default::default() };
    let verifier =
        sqlx_schema::verify::Verifier::builder(outside_statements_catalog(with_detach), server.scratch_source())
            .options(server.verification_options(options).await)
            .start()
            .await
            .unwrap();
    let report = verifier.run().await.unwrap();
    verifier.shutdown().await.unwrap();
    let report = report.to_string();
    assert!(!report.contains("FAIL"), "{report}");
    let mut expected = Vec::new();
    for number in 2..=4 {
        for recovery in ["resume", "abort"] {
            expected.push(format!("crash m_0002_indexes at InterruptedPreFile({number}), then {recovery}"));
            expected.push(format!("crash m_0002_indexes at StartedPreFile({number}), then {recovery}"));
        }
    }
    for number in 1..=3 {
        for recovery in ["resume", "abort"] {
            expected.push(format!("crash m_0002_indexes down at InterruptedPreFile({number}), then {recovery}"));
        }
    }
    expected.push("crash m_0002_indexes at InterruptedPostFile(1), then resume".to_owned());
    expected.push("crash m_0002_indexes at StartedPostFile(1), then resume".to_owned());
    if with_detach {
        for recovery in ["resume", "abort"] {
            for number in 1..=2 {
                expected.push(format!("crash m_0003_detach at InterruptedPreFile({number}), then {recovery}"));
                expected.push(format!("crash m_0003_detach at StartedPreFile({number}), then {recovery}"));
            }
        }
    }
    for check in expected {
        assert!(report.contains(&format!("PASS  {check}\n")), "{check}:\n{report}");
    }
    for post in ["InterruptedPostFile(1)", "StartedPostFile(1)", "UnrecordedPostFile(1)"] {
        assert!(!report.contains(&format!("{post}, then abort")), "{report}");
    }
}

/// Once the run started a post file's statement, abort refuses (it does
/// not undo post files) and status says so; resume finishes the direction.
#[tokio::test]
async fn abort_refuses_once_a_post_files_statement_started() {
    use sqlx_schema::{Direction, FaultInjector, FaultPoint, MigrationId};
    let server = TestServer::start().await;
    let database = server.create_database("runner_post_statement_started").await;
    let catalog = outside_statements_catalog(false);
    let crashing = Runner::builder(catalog.clone(), database.connect_options())
        .fault_injector(Arc::new(FaultInjector::interrupt_at(
            MigrationId::new("m_0002_indexes"),
            Direction::Up,
            FaultPoint::InterruptedPostFile(1),
            database.connect_options(),
        )))
        .build()
        .unwrap();
    assert!(crashing.upgrade().await.is_err());
    let invalid = "SELECT count(*) FROM pg_index WHERE indexrelid = 'item_both'::regclass AND NOT indisvalid";
    assert_eq!(database.count(invalid).await, 1, "the interrupted build left an invalid index");
    let runner = Runner::builder(catalog, database.connect_options()).build().unwrap();
    let half_done = runner.status().await.unwrap().half_done.expect("half-done");
    assert!(half_done.can_resume && !half_done.can_abort, "{half_done}");
    let refused = runner.abort().await.unwrap_err().to_string();
    assert!(refused.contains("abort"), "{refused}");
    runner.resume().await.unwrap();
    let valid = "SELECT count(*) FROM pg_index WHERE indexrelid = 'item_both'::regclass AND indisvalid";
    assert_eq!(database.count(valid).await, 1);
}

/// The precheck of a statement that runs outside a transaction resolves its
/// names as the statement will: not with a `search_path` the file before
/// it set.
#[tokio::test]
async fn the_precheck_does_not_use_an_earlier_files_search_path() {
    static MIGRATIONS: [EmbeddedMigration; 1] = [migration(
        "m_0001_index",
        &[
            SqlFile {
                file_name: "up.pre.sql",
                sql: "CREATE TABLE item (code int); SET search_path = app; CREATE TABLE first (x int);",
            },
            SqlFile { file_name: "up.pre.2.sql", sql: "CREATE UNIQUE INDEX CONCURRENTLY item_code ON item (code);" },
        ],
        &[],
    )];
    static RELEASES: &[ReleaseDefinition] =
        &[ReleaseDefinition::released("R1", None, &["m_0001_index"]), ReleaseDefinition::development("R1", &[])];
    let catalog = Arc::new(
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: &MIGRATIONS,
                releases: RELEASES,
                satisfies: &[],
                released_checksums: None,
                squashed: &[],
            },
            migration_definitions: &[],
        })
        .unwrap(),
    );
    let server = TestServer::start().await;
    let database = server.create_database("runner_precheck_search_path").await;
    // app.item has an invalid index of the name, which the precheck would
    // refuse if it looked there.
    let mut connection = database.connect().await;
    for statement in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.item (code int)",
        "INSERT INTO app.item VALUES (1), (1)",
        "CREATE UNIQUE INDEX CONCURRENTLY item_code ON app.item (code)",
    ] {
        let _ = sqlx::raw_sql(AssertSqlSafe(statement)).execute(&mut connection).await;
    }
    database.close(connection).await;
    Runner::builder(catalog, database.connect_options()).build().unwrap().upgrade().await.unwrap();
    let built = "SELECT count(*) FROM pg_index WHERE indexrelid = 'public.item_code'::regclass AND indisvalid";
    assert_eq!(database.count(built).await, 1);
}

/// What an interrupted statement leaves is part of the captured schema,
/// though an invalid index's definition looks like a built one's: an
/// invalid index (also a reindex's on a TOAST table, counted in its
/// table's schema) and a pending detach.
#[tokio::test]
async fn the_schema_shows_what_an_interrupted_statement_left() {
    use sqlx_schema::schema::DatabaseSchema;
    use sqlx_schema::{Direction, FaultInjector, FaultPoint, MigrationId};
    let server = TestServer::start().await;
    let with_detach = server.major_version().await >= 14;
    let interrupted = async |name: &'static str, migration: &'static str| {
        let database = server.create_database(name).await;
        let crashing = Runner::builder(outside_statements_catalog(with_detach), database.connect_options())
            .fault_injector(Arc::new(FaultInjector::interrupt_at(
                MigrationId::new(migration),
                Direction::Up,
                FaultPoint::InterruptedPreFile(2),
                database.connect_options(),
            )))
            .build()
            .unwrap();
        assert!(crashing.upgrade().await.is_err());
        database
    };
    let unsupported = async |database: &support::TestDatabase| {
        let mut connection = database.connect().await;
        let schema = DatabaseSchema::capture(&mut connection).await.unwrap();
        database.close(connection).await;
        let mut found: Vec<String> = schema
            .unsupported
            .iter()
            .map(|object| format!("{} {:?} {}", object.kind, object.schema, object.name))
            .collect();
        found.sort();
        found
    };

    let database = interrupted("runner_interrupted_index_schema", "m_0002_indexes").await;
    // A reindex of a table with a TOAST table, interrupted the same way:
    // cancelled while it waits for another session's lock.
    let mut blocker = database.connect().await;
    sqlx_schema::sqlx::raw_sql("BEGIN; LOCK TABLE item IN ROW EXCLUSIVE MODE").execute(&mut blocker).await.unwrap();
    let mut reindexing = database.connect().await;
    let process: i32 =
        sqlx_schema::sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut reindexing).await.unwrap();
    let reindex = tokio::spawn(async move {
        let result = sqlx_schema::sqlx::raw_sql("REINDEX TABLE CONCURRENTLY item").execute(&mut reindexing).await;
        (result.is_err(), reindexing)
    });
    loop {
        let blocked: bool = sqlx_schema::sqlx::query_scalar("SELECT pg_backend_pid() = ANY (pg_blocking_pids($1))")
            .bind(process)
            .fetch_one(&mut blocker)
            .await
            .unwrap();
        if blocked {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    sqlx_schema::sqlx::query("SELECT pg_cancel_backend($1)").bind(process).execute(&mut blocker).await.unwrap();
    let (failed, reindexing) = reindex.await.unwrap();
    assert!(failed, "the reindex was cancelled");
    sqlx_schema::sqlx::raw_sql("ROLLBACK").execute(&mut blocker).await.unwrap();
    sqlx_schema::sqlx::Connection::close(blocker).await.unwrap();
    database.close(reindexing).await;
    let found = unsupported(&database).await;
    let toast = found.iter().filter(|object| object.starts_with("invalid index Some(\"public\") pg_toast.pg_toast_"));
    assert_eq!(toast.count(), 1, "{found:?}");
    assert!(found.contains(&"invalid index Some(\"public\") public.item_code".to_owned()), "{found:?}");
    assert!(found.contains(&"invalid index Some(\"public\") public.item_note_ccnew".to_owned()), "{found:?}");
    if with_detach {
        let database = interrupted("runner_interrupted_detach_schema", "m_0003_detach").await;
        assert_eq!(unsupported(&database).await, ["pending partition detach Some(\"public\") public.measure_1"]);
    }
}

fn single_release_catalog(
    migrations: &'static [EmbeddedMigration],
    releases: &'static [ReleaseDefinition],
    definitions: &'static [MigrationDefinition],
) -> Arc<MigrationCatalog> {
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

/// A post file's `VACUUM` or plain `REINDEX` that failed changed nothing an
/// abort would have to undo, so abort stays possible.
#[tokio::test]
async fn abort_is_possible_after_a_post_files_plain_reindex_failed() {
    static MIGRATIONS: [EmbeddedMigration; 1] = [EmbeddedMigration {
        id: "m_0001_reindex",
        up: DirectionFiles {
            pre: &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE extra (x int);" }],
            post: &[SqlFile { file_name: "up.post.sql", sql: "REINDEX INDEX no_such_index;" }],
            abort: Some(SqlFile { file_name: "up.abort.sql", sql: "DROP TABLE IF EXISTS extra;" }),
        },
        down: DirectionFiles::EMPTY,
        depends_on: &[],
        copy_of: None,
    }];
    static RELEASES: &[ReleaseDefinition] =
        &[ReleaseDefinition::released("R1", None, &["m_0001_reindex"]), ReleaseDefinition::development("R1", &[])];
    static DEFINITIONS: &[MigrationDefinition] = &[MigrationDefinition {
        up: ExecutionMode::Phased { resumable: true, abortable: true },
        ..MigrationDefinition::defaults("m_0001_reindex")
    }];
    let catalog = single_release_catalog(&MIGRATIONS, RELEASES, DEFINITIONS);
    let server = TestServer::start().await;
    let database = server.create_database("runner_abort_after_failed_reindex").await;
    let runner = Runner::builder(catalog, database.connect_options()).build().unwrap();
    let failed = runner.upgrade().await.unwrap_err().to_string();
    assert!(failed.contains("no_such_index"), "{failed}");
    let half_done = runner.status().await.unwrap().half_done.expect("half-done");
    assert!(half_done.can_abort, "{half_done}");
    runner.abort().await.unwrap();
    assert_eq!(database.count("SELECT count(*) FROM pg_tables WHERE tablename = 'extra'").await, 0);
}

/// Only a superuser can drop the index an interrupted `REINDEX TABLE
/// CONCURRENTLY` leaves on a TOAST table, so without one the run refuses
/// it before it starts.
#[tokio::test]
async fn a_concurrent_reindex_of_a_table_with_toast_needs_a_superuser() {
    static MIGRATIONS: [EmbeddedMigration; 2] = [
        migration(
            "m_0001_doc",
            &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE doc (id int PRIMARY KEY, body text);" }],
            &[],
        ),
        migration(
            "m_0002_reindex",
            &[SqlFile { file_name: "up.pre.sql", sql: "REINDEX TABLE CONCURRENTLY doc;" }],
            &[],
        ),
    ];
    static RELEASES: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["m_0001_doc", "m_0002_reindex"]),
        ReleaseDefinition::development("R1", &[]),
    ];
    let catalog = single_release_catalog(&MIGRATIONS, RELEASES, &[]);
    let server = TestServer::start().await;
    let database = server.create_database("runner_reindex_toast").await;
    let superuser =
        database.count("SELECT count(*) FROM pg_roles WHERE rolname = current_user AND rolsuper").await == 1;
    let runner = Runner::builder(catalog, database.connect_options()).build().unwrap();
    let upgraded = runner.upgrade().await;
    if superuser {
        upgraded.unwrap();
    } else {
        let refused = upgraded.unwrap_err().to_string();
        assert!(refused.contains("roles other than superusers normally cannot drop"), "{refused}");
        let leftovers = "SELECT count(*) FROM pg_index WHERE NOT indisvalid";
        assert_eq!(database.count(leftovers).await, 0, "refused before it started");
    }
}

/// Only the owner of a table can drop the invalid indexes an interrupted
/// `REINDEX CONCURRENTLY` leaves (PostgreSQL 17+ lets a role with
/// `MAINTAIN` reindex), so another role is refused before it starts.
#[tokio::test]
async fn a_concurrent_reindex_needs_the_tables_owner() {
    static MIGRATIONS: [EmbeddedMigration; 1] = [migration(
        "m_0001_reindex",
        &[SqlFile { file_name: "up.pre.sql", sql: "REINDEX INDEX CONCURRENTLY public.owned_pkey;" }],
        &[],
    )];
    static RELEASES: &[ReleaseDefinition] =
        &[ReleaseDefinition::released("R1", None, &["m_0001_reindex"]), ReleaseDefinition::development("R1", &[])];
    let catalog = single_release_catalog(&MIGRATIONS, RELEASES, &[]);
    let server = TestServer::start().await;
    let database = server.create_database("runner_reindex_owner").await;
    if database.count("SELECT count(*) FROM pg_roles WHERE rolname = current_user AND rolsuper").await == 0 {
        // Another role is needed, which only a superuser may create here.
        return;
    }
    let mut connection = database.connect().await;
    sqlx_schema::sqlx::raw_sql(
        "DO $$ BEGIN
           IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'reindex_maintainer') THEN
             CREATE ROLE reindex_maintainer LOGIN PASSWORD 'reindex_maintainer';
           END IF;
         END $$;
         CREATE TABLE public.owned (id int PRIMARY KEY);
         GRANT CREATE ON SCHEMA public TO reindex_maintainer;",
    )
    .execute(&mut connection)
    .await
    .unwrap();
    if server.major_version().await >= 17 {
        sqlx_schema::sqlx::raw_sql("GRANT MAINTAIN ON public.owned TO reindex_maintainer")
            .execute(&mut connection)
            .await
            .unwrap();
    }
    database.close(connection).await;
    let options = database.connect_options().username("reindex_maintainer").password("reindex_maintainer");
    let runner = Runner::builder(catalog, options).build().unwrap();
    let refused = runner.upgrade().await.unwrap_err().to_string();
    assert!(refused.contains("needs to be run by the owner of public.owned"), "{refused}");
    assert_eq!(database.count("SELECT count(*) FROM pg_index WHERE NOT indisvalid").await, 0);
}

/// Code that switches the session to `app_owner` and leaves it there.
struct SetsRole;

#[async_trait]
impl MigrationCode for SetsRole {
    async fn up(&self, connection: &mut PgConnection, _context: &MigrationContext) -> MigrationCodeResult {
        sqlx_schema::sqlx::raw_sql("SET ROLE app_owner; CREATE TABLE by_code (x int);")
            .execute(&mut *connection)
            .await?;
        Ok(())
    }

    async fn abort(&self, connection: &mut PgConnection, _context: &MigrationContext) -> MigrationCodeResult {
        sqlx_schema::sqlx::raw_sql("SET ROLE app_owner;").execute(&mut *connection).await?;
        Ok(())
    }
}

/// A file or code may `SET ROLE` (or `SET SESSION AUTHORIZATION`) for its
/// own work, to a role with no rights on the state tables: the state is
/// still written by the session's own role, after every file and code, in
/// both modes and in an abort.
#[tokio::test]
async fn a_role_set_by_a_file_or_code_does_not_write_the_state() {
    static MIGRATIONS: [EmbeddedMigration; 3] = [
        EmbeddedMigration {
            id: "m_0001_single",
            up: DirectionFiles {
                pre: &[
                    SqlFile { file_name: "up.pre.sql", sql: "SET ROLE app_owner; CREATE TABLE a (x int);" },
                    SqlFile { file_name: "up.pre.2.sql", sql: "SET ROLE app_owner; CREATE TABLE b (x int);" },
                ],
                post: &[
                    SqlFile {
                        file_name: "up.post.sql",
                        sql: "SET SESSION AUTHORIZATION app_owner; CREATE TABLE c (x int);",
                    },
                    SqlFile { file_name: "up.post.2.sql", sql: "SET ROLE app_owner; CREATE TABLE d (x int);" },
                ],
                abort: None,
            },
            down: DirectionFiles::EMPTY,
            depends_on: &[],
            copy_of: None,
        },
        EmbeddedMigration {
            id: "m_0002_phased",
            up: DirectionFiles {
                pre: &[SqlFile { file_name: "up.pre.sql", sql: "SET ROLE app_owner; CREATE TABLE e (x int);" }],
                post: &[],
                abort: None,
            },
            down: DirectionFiles::EMPTY,
            depends_on: &[],
            copy_of: None,
        },
        EmbeddedMigration {
            id: "m_0003_aborted",
            up: DirectionFiles {
                pre: &[
                    SqlFile { file_name: "up.pre.sql", sql: "SET ROLE app_owner; CREATE TABLE f (x int);" },
                    SqlFile { file_name: "up.pre.2.sql", sql: "SELECT 1 / 0;" },
                ],
                post: &[],
                abort: Some(SqlFile { file_name: "up.abort.sql", sql: "SET ROLE app_owner; DROP TABLE IF EXISTS f;" }),
            },
            down: DirectionFiles::EMPTY,
            depends_on: &[],
            copy_of: None,
        },
    ];
    static RELEASES: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["m_0001_single", "m_0002_phased", "m_0003_aborted"]),
        ReleaseDefinition::development("R1", &[]),
    ];
    static DEFINITIONS: &[MigrationDefinition] = &[
        MigrationDefinition {
            up: ExecutionMode::Phased { resumable: true, abortable: false },
            code: Some(|| Box::new(SetsRole)),
            ..MigrationDefinition::defaults("m_0002_phased")
        },
        MigrationDefinition {
            up: ExecutionMode::Phased { resumable: true, abortable: true },
            code: Some(|| Box::new(SetsRole)),
            ..MigrationDefinition::defaults("m_0003_aborted")
        },
    ];
    let catalog = single_release_catalog(&MIGRATIONS, RELEASES, DEFINITIONS);
    let server = TestServer::start().await;
    let database = server.create_database("runner_session_role").await;
    if database.count("SELECT count(*) FROM pg_roles WHERE rolname = current_user AND rolsuper").await == 0 {
        // Another role is needed, which only a superuser may create here.
        return;
    }
    let mut connection = database.connect().await;
    sqlx_schema::sqlx::raw_sql(
        "DO $$ BEGIN
           IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'app_owner') THEN CREATE ROLE app_owner; END IF;
         END $$;
         GRANT CREATE ON SCHEMA public TO app_owner;",
    )
    .execute(&mut connection)
    .await
    .unwrap();
    database.close(connection).await;
    let runner = Runner::builder(catalog, database.connect_options()).build().unwrap();
    let failed = runner.upgrade().await.unwrap_err().to_string();
    assert!(failed.contains("division by zero"), "{failed}");
    runner.abort().await.unwrap();
    let owned = "SELECT count(*) FROM pg_tables WHERE tablename IN ('a', 'b', 'c', 'd', 'e', 'by_code') \
                 AND tableowner = 'app_owner'";
    assert_eq!(database.count(owned).await, 6);
    assert_eq!(database.count("SELECT count(*) FROM pg_tables WHERE tablename = 'f'").await, 0);
    let done = "SELECT count(*) FROM migration_state WHERE phase = 'post_done' AND direction = 'up'";
    assert_eq!(database.count(done).await, 2, "the third returned to before its up");
}

/// Code that creates a table named after its migration.
struct CreatesTable;

#[async_trait]
impl MigrationCode for CreatesTable {
    async fn up(&self, connection: &mut PgConnection, context: &MigrationContext) -> MigrationCodeResult {
        let table = format!("by_{}", context.migration().as_str().replace('_', ""));
        sqlx_schema::sqlx::raw_sql(AssertSqlSafe(format!("CREATE TABLE {table} (x int)")))
            .execute(&mut *connection)
            .await?;
        Ok(())
    }
}

/// Phased code that switches the session to `steps_owner`, which has no
/// rights on the state tables, and leaves it so.
struct SetsStepsOwnerRole;

#[async_trait]
impl MigrationCode for SetsStepsOwnerRole {
    async fn up(&self, connection: &mut PgConnection, _context: &MigrationContext) -> MigrationCodeResult {
        sqlx_schema::sqlx::raw_sql("SET ROLE steps_owner").execute(&mut *connection).await?;
        Ok(())
    }
}

/// A squash's merged code runs an original's code with the session's own
/// role, as the original ran, even after an SQL step that set another; and
/// a phased one records the step reached with that role too, even after
/// code that set another.
#[tokio::test]
async fn merged_steps_run_code_and_record_steps_with_the_sessions_own_role() {
    use sqlx_schema::{Step, Steps};
    static STEPS: &[Step] =
        &[Step::Sql("SET ROLE steps_owner; CREATE TABLE by_sql (x int);"), Step::Code(Some(|| Box::new(CreatesTable)))];
    static PHASED_STEPS: &[Step] = &[
        Step::Sql("SET ROLE steps_owner; CREATE TABLE by_phased_sql (x int);"),
        Step::Code(Some(|| Box::new(CreatesTable))),
        Step::Code(Some(|| Box::new(SetsStepsOwnerRole))),
        Step::Sql("CREATE TABLE after_role (x int);"),
    ];
    static MIGRATIONS: [EmbeddedMigration; 2] =
        [migration("m_0001_single", &[], &[]), migration("m_0002_phased", &[], &[])];
    static RELEASES: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["m_0001_single", "m_0002_phased"]),
        ReleaseDefinition::development("R1", &[]),
    ];
    static DEFINITIONS: &[MigrationDefinition] = &[
        MigrationDefinition {
            code: Some(|| Box::new(Steps::new(STEPS, &[]))),
            ..MigrationDefinition::defaults("m_0001_single")
        },
        MigrationDefinition {
            up: ExecutionMode::Phased { resumable: true, abortable: false },
            code: Some(|| Box::new(Steps::new(PHASED_STEPS, &[]))),
            ..MigrationDefinition::defaults("m_0002_phased")
        },
    ];
    let catalog = single_release_catalog(&MIGRATIONS, RELEASES, DEFINITIONS);
    let server = TestServer::start().await;
    let database = server.create_database("runner_steps_role").await;
    if database.count("SELECT count(*) FROM pg_roles WHERE rolname = current_user AND rolsuper").await == 0 {
        // Another role is needed, which only a superuser may create here.
        return;
    }
    let mut connection = database.connect().await;
    sqlx_schema::sqlx::raw_sql(
        "DO $$ BEGIN
           IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'steps_owner') THEN CREATE ROLE steps_owner; END IF;
         END $$;
         GRANT CREATE ON SCHEMA public TO steps_owner;",
    )
    .execute(&mut connection)
    .await
    .unwrap();
    database.close(connection).await;
    let runner = Runner::builder(catalog, database.connect_options()).build().unwrap();
    runner.upgrade().await.unwrap();
    let owner = |table: &'static str| {
        let database = &database;
        async move {
            database
                .count(&format!(
                    "SELECT count(*) FROM pg_tables WHERE tablename = '{table}' AND tableowner = 'steps_owner'"
                ))
                .await
        }
    };
    assert_eq!(owner("by_sql").await, 1);
    assert_eq!(owner("by_m0001single").await, 0, "the code ran with the session's own role");
    assert_eq!((owner("by_phased_sql").await, owner("by_m0002phased").await), (1, 0));
    // The step after the role-setting code was recorded, by the session's own role.
    assert_eq!(database.count("SELECT count(*) FROM pg_tables WHERE tablename = 'after_role'").await, 1);
}
