//! Runner scenarios against a real PostgreSQL server (see `support`).

mod support;

use std::time::{Duration, Instant};

use sqlx_schema::verify::{DatabaseState, VerificationHooks};
use sqlx_schema::{
    Direction, Error, FaultInjector, FaultPoint, MigrationId, Phase, PlanError, ReleaseMatch, SimulatedCrash,
};
use sqlx_schema_example::ExampleVerificationHooks;
use support::TestDatabase;

const SPLIT_NAME: MigrationId = MigrationId::new("r2_0001_split_name");
const NORMALIZE_NAMES: MigrationId = MigrationId::new("r2_0002_normalize_names");

/// Assert that `result` failed with the crash injected at `point` in
/// `migration`, and not with some other error (such as a refused
/// maintenance check), which would leave the state somewhere else.
fn assert_simulated_crash<T: std::fmt::Debug>(result: Result<T, Error>, migration: MigrationId, point: FaultPoint) {
    match result {
        Err(Error::MigrationFailed { migration: failed, source, .. }) => {
            let crash = source
                .downcast_ref::<SimulatedCrash>()
                .unwrap_or_else(|| panic!("expected a simulated crash of {migration}, got: {source}"));
            assert_eq!((failed, crash.migration, crash.point), (migration, migration, point));
        }
        other => panic!("expected a simulated crash of {migration} at {point:?}, got {other:?}"),
    }
}

fn exactly(release: &str) -> ReleaseMatch {
    ReleaseMatch::Exactly(sqlx_schema_example::catalog().find_release(release).unwrap())
}

/// Bring a database to R1p1 with the example seed data (2500 persons, so
/// the batched migrations run three batches).
async fn database_at_release_1_patch_1(name: &str) -> TestDatabase {
    let database = TestDatabase::create(name).await;
    let runner = database.runner();
    runner.upgrade(Some("R1")).await.unwrap();
    database.seed("R1").await;
    runner.upgrade(Some("R1p1")).await.unwrap();
    database.seed("R1p1").await;
    database
}

async fn assert_invariants_and_seals(database: &TestDatabase) {
    let status = database.runner().status().await.unwrap();
    let state = DatabaseState { applied: status.applied, release: status.release };
    let mut connection = database.connect().await;
    ExampleVerificationHooks.check_invariants(&mut connection, &state).await.unwrap();
    ExampleVerificationHooks.verify_seals(&mut connection, &state).await.unwrap();
    database.close(connection).await;
}

#[tokio::test]
async fn fresh_install_reaches_main_head_then_development() {
    let database = TestDatabase::create("runner_fresh").await;
    let runner = database.runner();

    let outcome = runner.upgrade(None).await.unwrap();
    assert_eq!(outcome.migrations.len(), 8, "R3 lineage: {:?}", outcome.migrations);
    assert_eq!(runner.status().await.unwrap().release, exactly("R3"));

    let outcome = runner.upgrade(Some("development")).await.unwrap();
    assert_eq!(outcome.migrations, [MigrationId::new("dev_0001_add_phone"), MigrationId::new("dev_0002_phone_index")]);
    assert_eq!(runner.status().await.unwrap().release, exactly("development"));
    assert!(runner.upgrade(Some("development")).await.unwrap().migrations.is_empty());
}

#[tokio::test]
async fn patch_line_upgrades_to_newest_release_without_running_the_fix_twice() {
    let database = database_at_release_1_patch_1("runner_patch_line").await;
    let runner = database.runner();
    runner.upgrade(Some("R1p3")).await.unwrap();
    assert_eq!(database.count("SELECT count(*) FROM person WHERE email <> lower(email)").await, 0);

    // R1p3 was released after R2, so R2 itself cannot take this database.
    let error = runner.plan(Some("R2")).await.unwrap_err();
    assert!(matches!(error, Error::Plan(PlanError::MigrationsNotOnTargetLine { .. })), "{error}");

    let plan = runner.plan(None).await.unwrap();
    let planned: Vec<&str> = plan.migrations_to_apply.iter().map(|migration| migration.as_str()).collect();
    assert_eq!(
        planned,
        ["r2_0001_split_name", "r2_0002_normalize_names", "r2_0003_document_whitespace", "r3_0001_display_name_index"]
    );
    assert_eq!(plan.skipped_migrations[0].migration.as_str(), "r2p1_0001_lowercase_email");

    runner.upgrade(None).await.unwrap();
    assert_eq!(runner.status().await.unwrap().release, exactly("R3"));
    assert_eq!(
        database.count("SELECT count(*) FROM migration_state WHERE migration_id = 'r2p1_0001_lowercase_email'").await,
        0
    );
    assert_invariants_and_seals(&database).await;
}

#[tokio::test]
async fn resume_continues_from_the_checkpoint() {
    let database = database_at_release_1_patch_1("runner_resume").await;

    let crashing =
        database.runner_with_fault(FaultInjector::fail_at(SPLIT_NAME, Direction::Up, FaultPoint::AfterBatch(2)));
    assert_simulated_crash(crashing.upgrade(None).await, SPLIT_NAME, FaultPoint::AfterBatch(2));

    let runner = database.runner();
    let half_done = runner.status().await.unwrap().half_done.expect("half-done after the crash");
    assert_eq!(
        (half_done.migration, half_done.direction, half_done.phase),
        (SPLIT_NAME, Direction::Up, Phase::PreDone)
    );
    assert!(half_done.can_resume && half_done.can_abort && half_done.checkpoint.is_some());
    assert_eq!(database.count("SELECT count(*) FROM person WHERE first_name IS NOT NULL").await, 2000);

    // Upgrading again is refused until the half-done migration is resumed or aborted.
    assert!(matches!(runner.upgrade(None).await, Err(Error::HalfDone(_))));

    // Crash once more after one batch. Continuing from the checkpoint
    // processes rows 2001-2500; restarting from scratch would stay at 2000.
    let crashing_again =
        database.runner_with_fault(FaultInjector::fail_at(SPLIT_NAME, Direction::Up, FaultPoint::AfterBatch(1)));
    assert_simulated_crash(crashing_again.resume().await, SPLIT_NAME, FaultPoint::AfterBatch(1));
    assert_eq!(database.count("SELECT count(*) FROM person WHERE first_name IS NOT NULL").await, 2500);

    runner.resume().await.unwrap();
    assert!(!database.has_column("person", "full_name").await, "post phase ran");
    runner.upgrade(None).await.unwrap();
    assert_eq!(runner.status().await.unwrap().release, exactly("R3"));
    assert_invariants_and_seals(&database).await;
}

#[tokio::test]
async fn abort_with_sql_returns_to_the_previous_state() {
    let database = database_at_release_1_patch_1("runner_abort_sql").await;
    let crashing =
        database.runner_with_fault(FaultInjector::fail_at(SPLIT_NAME, Direction::Up, FaultPoint::AfterBatch(1)));
    assert_simulated_crash(crashing.upgrade(None).await, SPLIT_NAME, FaultPoint::AfterBatch(1));

    let runner = database.runner();
    let aborted = runner.abort().await.unwrap();
    assert_eq!(aborted.migration, SPLIT_NAME);

    let status = runner.status().await.unwrap();
    assert!(status.half_done.is_none());
    assert_eq!(status.release, exactly("R1p2"));
    assert!(database.has_column("person", "full_name").await);
    assert!(!database.has_column("person", "first_name").await);

    runner.upgrade(None).await.unwrap();
    assert_eq!(runner.status().await.unwrap().release, exactly("R3"));
}

#[tokio::test]
async fn abort_with_undo_table_restores_names_even_when_interrupted() {
    let database = database_at_release_1_patch_1("runner_abort_undo").await;
    let crashing =
        database.runner_with_fault(FaultInjector::fail_at(NORMALIZE_NAMES, Direction::Up, FaultPoint::AfterBatch(2)));
    assert_simulated_crash(crashing.upgrade(None).await, NORMALIZE_NAMES, FaultPoint::AfterBatch(2));
    // 2000 of 2500 rows were rewritten in place; 625 rows had first name "aDA".
    assert!(database.count("SELECT count(*) FROM person WHERE first_name = 'aDA'").await < 625);

    // The abort itself is interrupted after restoring one batch.
    let interrupted =
        database.runner_with_fault(FaultInjector::fail_at(NORMALIZE_NAMES, Direction::Up, FaultPoint::AfterBatch(1)));
    assert_simulated_crash(interrupted.abort().await, NORMALIZE_NAMES, FaultPoint::AfterBatch(1));

    let runner = database.runner();
    let half_done = runner.status().await.unwrap().half_done.expect("still half-done");
    assert_eq!(half_done.phase, Phase::Aborting);
    assert!(!half_done.can_resume, "resume is refused once an abort started");
    assert!(matches!(runner.resume().await, Err(Error::NotAllowed(_))));

    runner.abort().await.unwrap();
    assert_eq!(database.count("SELECT count(*) FROM person WHERE first_name = 'aDA'").await, 625);
    assert!(!database.has_column("person", "display_name").await);
    assert!(!database.has_table("migration_undo_r2_0002").await);
    assert!(matches!(runner.status().await.unwrap().release, ReleaseMatch::Between { .. }));

    runner.upgrade(None).await.unwrap();
    assert_eq!(runner.status().await.unwrap().release, exactly("R3"));
    assert_invariants_and_seals(&database).await;
}

#[tokio::test]
async fn power_loss_during_the_code_phase_can_be_resumed() {
    let database = database_at_release_1_patch_1("runner_power_loss").await;

    // Run the upgrade slowly in a task and drop it (closing its connection,
    // like a crashed process) once the first batch has committed.
    let slow =
        database.runner_with_fault(FaultInjector::delay_batches(SPLIT_NAME, Direction::Up, Duration::from_millis(400)));
    let task = tokio::spawn(async move { slow.upgrade(None).await });
    let started = Instant::now();
    while database.try_count("SELECT count(*) FROM person WHERE first_name IS NOT NULL").await.unwrap_or(0) == 0 {
        if task.is_finished() {
            panic!("the upgrade ended before the first batch: {:?}", task.await);
        }
        assert!(started.elapsed() < Duration::from_secs(20), "the upgrade made no progress");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    task.abort();
    let _ = task.await;
    database.wait_until_no_sessions().await;

    let runner = database.runner();
    let half_done = runner.status().await.unwrap().half_done.expect("half-done after power loss");
    assert_eq!((half_done.migration, half_done.phase), (SPLIT_NAME, Phase::PreDone));
    let processed = database.count("SELECT count(*) FROM person WHERE first_name IS NOT NULL").await;
    assert!(processed > 0 && processed < 2500 && processed % 1000 == 0, "only whole batches committed: {processed}");

    runner.resume().await.unwrap();
    runner.upgrade(None).await.unwrap();
    assert_eq!(database.count("SELECT count(*) FROM person WHERE first_name IS NULL").await, 0);
    assert_invariants_and_seals(&database).await;
}

#[tokio::test]
async fn refuses_to_run_outside_maintenance_mode() {
    let database = TestDatabase::create("runner_maintenance").await;
    let _application = database.connect().await;

    let error = database.runner().upgrade(None).await.unwrap_err();
    assert!(matches!(error, Error::NotInMaintenanceMode { sessions: 1, .. }), "{error}");

    let disconnecting = database.runner_builder().disconnect_other_sessions(true).build().unwrap();
    assert_eq!(disconnecting.upgrade(None).await.unwrap().migrations.len(), 8);
}

#[tokio::test]
async fn changed_development_migrations_warn_and_changed_released_migrations_block() {
    let database = TestDatabase::create("runner_checksums").await;
    let runner = database.runner();
    runner.upgrade(Some("development")).await.unwrap();

    // Simulate editing SQL after it was applied, by changing the stored checksum.
    let change_checksum = |migration: &'static str| {
        let database = &database;
        async move {
            let mut connection = database.connect().await;
            sqlx_schema::sqlx::query("UPDATE migration_state SET checksum = '\\x00' WHERE migration_id = $1")
                .bind(migration)
                .execute(&mut connection)
                .await
                .unwrap();
            database.close(connection).await;
        }
    };

    change_checksum("dev_0001_add_phone").await;
    let outcome = runner.upgrade(Some("development")).await.unwrap();
    assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);

    change_checksum("r1p1_0001_add_email").await;
    let error = runner.upgrade(Some("development")).await.unwrap_err();
    assert!(
        matches!(error, Error::ChangedReleasedMigrations(ref migrations) if migrations[0].contains("r1p1_0001_add_email")),
        "{error}"
    );
    assert_eq!(runner.status().await.unwrap().changed_migrations.len(), 2);
}

#[tokio::test]
async fn revert_takes_newest_migrations_first_and_refuses_irreversible_migrations() {
    let database = TestDatabase::create("runner_revert").await;
    let runner = database.runner();
    runner.upgrade(Some("development")).await.unwrap();

    let reverted = runner.revert(2).await.unwrap();
    assert_eq!(reverted.migrations, [MigrationId::new("dev_0002_phone_index"), MigrationId::new("dev_0001_add_phone")]);
    assert_eq!(runner.status().await.unwrap().release, exactly("R3"));
    assert!(!database.has_column("person", "phone").await);

    runner.revert(1).await.unwrap();
    assert_eq!(runner.status().await.unwrap().release, exactly("R2p1"));

    let error = runner.revert(1).await.unwrap_err();
    assert!(matches!(error, Error::NotAllowed(_)), "r2p1_0001 has no down files: {error}");
}
