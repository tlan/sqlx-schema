//! The checksum a migration was applied with survives a revert that is
//! aborted, abort refuses changed released migrations like resume does, and
//! SQL files are sent the way they are checksummed (without a byte order mark).

mod support;

use std::sync::Arc;

use sqlx_schema::{
    CatalogDefinition, Direction, DirectionFiles, EmbeddedMigration, EmbeddedMigrations, Error, ExecutionMode,
    FaultInjector, FaultPoint, MigrationCatalog, MigrationDefinition, MigrationId, ReleaseDefinition, Runner,
    RunnerOptions, SqlFile,
};
use support::{TestDatabase, TestServer};

const ADD_COLUMN: MigrationId = MigrationId::new("b_add_column");

const CREATE_TABLE: EmbeddedMigration = EmbeddedMigration {
    id: "a_create_table",
    up: DirectionFiles {
        pre: &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE t (x int);" }],
        post: &[],
        abort: None,
    },
    down: DirectionFiles {
        pre: &[SqlFile { file_name: "down.pre.sql", sql: "DROP TABLE t;" }],
        post: &[],
        abort: None,
    },
    depends_on: &[],
    copy_of: None,
};

/// `b_add_column` with `up_sql`; its down direction is phased and abortable:
/// the pre phase renames the column away, abort renames it back.
const fn add_column(up_sql: &'static [SqlFile]) -> EmbeddedMigration {
    EmbeddedMigration {
        id: "b_add_column",
        up: DirectionFiles { pre: up_sql, post: &[], abort: None },
        down: DirectionFiles {
            pre: &[SqlFile { file_name: "down.pre.sql", sql: "ALTER TABLE t RENAME COLUMN y TO y_old;" }],
            post: &[SqlFile { file_name: "down.post.sql", sql: "ALTER TABLE t DROP COLUMN y_old;" }],
            abort: Some(SqlFile { file_name: "down.abort.sql", sql: "ALTER TABLE t RENAME COLUMN y_old TO y;" }),
        },
        depends_on: &[],
        copy_of: None,
    }
}

static ORIGINAL: &[EmbeddedMigration] =
    &[CREATE_TABLE, add_column(&[SqlFile { file_name: "up.pre.sql", sql: "ALTER TABLE t ADD COLUMN y int;" }])];
static EDITED: &[EmbeddedMigration] =
    &[CREATE_TABLE, add_column(&[SqlFile { file_name: "up.pre.sql", sql: "ALTER TABLE t ADD COLUMN y bigint;" }])];

static DEFINITIONS: &[MigrationDefinition] = &[MigrationDefinition {
    down: ExecutionMode::Phased { resumable: true, abortable: true },
    ..MigrationDefinition::defaults("b_add_column")
}];

/// `b_add_column` in development.
static IN_DEVELOPMENT: &[ReleaseDefinition] = &[
    ReleaseDefinition::released("R1", None, &["a_create_table"]),
    ReleaseDefinition::development("R1", &["b_add_column"]),
];
/// `b_add_column` released in R2.
static RELEASED: &[ReleaseDefinition] = &[
    ReleaseDefinition::released("R1", None, &["a_create_table"]),
    ReleaseDefinition::released("R2", Some("R1"), &["b_add_column"]),
    ReleaseDefinition::development("R2", &[]),
];

fn catalog(migrations: &'static [EmbeddedMigration], releases: &'static [ReleaseDefinition]) -> Arc<MigrationCatalog> {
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
            migration_definitions: DEFINITIONS,
        })
        .unwrap(),
    )
}

fn runner(catalog: &Arc<MigrationCatalog>, database: &TestDatabase, fault: Option<FaultInjector>) -> Runner {
    let options = RunnerOptions { fault_injector: fault.map(Arc::new), ..RunnerOptions::default() };
    Runner::builder(catalog.clone(), database.connect_options()).options(options).build().unwrap()
}

/// Apply everything with the original files, then (with `revert_with`'s
/// files) crash the revert of `b_add_column` after its down pre phase.
async fn half_reverted(
    name: &str,
    releases: &'static [ReleaseDefinition],
    revert_with: &'static [EmbeddedMigration],
) -> TestDatabase {
    let database = TestServer::start().await.create_database(name).await;
    runner(&catalog(ORIGINAL, releases), &database, None).upgrade_to("development").await.unwrap();
    let crash = FaultInjector::fail_at(ADD_COLUMN, Direction::Down, FaultPoint::AfterPrePhase);
    assert!(runner(&catalog(revert_with, releases), &database, Some(crash)).revert(1).await.is_err());
    database
}

#[tokio::test]
async fn aborted_revert_keeps_the_checksum_the_migration_was_applied_with() {
    // A developer edits a development migration that is applied, starts
    // reverting it with the edited files, and aborts the revert.
    let database = half_reverted("state_checksum_abort", IN_DEVELOPMENT, EDITED).await;
    let edited = catalog(EDITED, IN_DEVELOPMENT);
    runner(&edited, &database, None).abort().await.unwrap();

    let status = runner(&edited, &database, None).status().await.unwrap();
    assert!(status.half_done.is_none());
    let changed: Vec<MigrationId> = status.changed_migrations.iter().map(|changed| changed.migration).collect();
    assert_eq!(changed, [ADD_COLUMN], "the edit is still reported after the abort");
    // With the original files nothing has changed.
    let original = runner(&catalog(ORIGINAL, IN_DEVELOPMENT), &database, None).status().await.unwrap();
    assert!(original.changed_migrations.is_empty());
}

#[tokio::test]
async fn abort_refuses_changed_released_migrations() {
    let database = half_reverted("state_checksum_released", RELEASED, ORIGINAL).await;
    let refused = runner(&catalog(EDITED, RELEASED), &database, None).abort().await;
    assert!(
        matches!(&refused, Err(Error::ChangedReleasedMigrations(migrations)) if migrations[0].migration.as_str() == "b_add_column"),
        "{refused:?}"
    );
    // The build it ran with can still abort.
    runner(&catalog(ORIGINAL, RELEASED), &database, None).abort().await.unwrap();
}

#[tokio::test]
async fn a_file_with_a_byte_order_mark_runs() {
    static WITH_BOM: &[EmbeddedMigration] = &[EmbeddedMigration {
        id: "a_create_table",
        up: DirectionFiles {
            pre: &[SqlFile { file_name: "up.pre.sql", sql: "\u{feff}CREATE TABLE t (x int);" }],
            post: &[],
            abort: None,
        },
        down: DirectionFiles::EMPTY,
        depends_on: &[],
        copy_of: None,
    }];
    static RELEASES: &[ReleaseDefinition] =
        &[ReleaseDefinition::released("R1", None, &["a_create_table"]), ReleaseDefinition::development("R1", &[])];
    let database = TestServer::start().await.create_database("state_byte_order_mark").await;
    let catalog = Arc::new(
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: WITH_BOM,
                releases: RELEASES,
                satisfies: &[],
                released_checksums: None,
                squashed: &[],
            },
            migration_definitions: &[],
        })
        .unwrap(),
    );
    runner(&catalog, &database, None).upgrade().await.unwrap();
    assert!(database.has_table("t").await);
}
