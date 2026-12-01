//! Runner scenarios against a real PostgreSQL server (see `support`).

mod support;

use std::time::{Duration, Instant};

use sqlx_schema::verify::{DatabaseState, VerificationHooks};
use sqlx_schema::{
    Direction, Error, FaultInjector, FaultPoint, MigrationId, Phase, PlanError, ReleaseMatch, SimulatedCrash,
    StartupPolicy,
};
use sqlx_schema_example::ExampleVerificationHooks;
use support::TestDatabase;

const SPLIT_NAME: MigrationId = MigrationId::new("0004_split_name");
const NORMALIZE_NAMES: MigrationId = MigrationId::new("0005_normalize_names");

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
    ReleaseMatch::Exactly(sqlx_schema_example::catalog().unwrap().find_release(release).unwrap())
}

/// Bring a database to R1p1 with the example seed data (2500 persons, so
/// the batched migrations run three batches).
async fn database_at_release_1_patch_1(name: &str) -> TestDatabase {
    let database = TestDatabase::create(name).await;
    let runner = database.runner();
    runner.upgrade_to("R1").await.unwrap();
    database.seed("R1").await;
    runner.upgrade_to("R1p1").await.unwrap();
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
    // By default a build targets everything it contains.
    assert_eq!(runner.target_release().as_str(), "development");

    let outcome = runner.upgrade_to("R3").await.unwrap();
    assert_eq!(outcome.migrations.len(), 8, "R3 lineage: {:?}", outcome.migrations);
    assert_eq!(runner.status().await.unwrap().release, exactly("R3"));

    let outcome = runner.upgrade().await.unwrap();
    assert_eq!(outcome.migrations, [MigrationId::new("0010_add_phone"), MigrationId::new("0011_phone_index")]);
    assert_eq!(runner.status().await.unwrap().release, exactly("development"));
    assert!(runner.upgrade().await.unwrap().migrations.is_empty());
}

#[tokio::test]
async fn patch_line_upgrades_to_newest_release_without_running_the_fix_twice() {
    let database = database_at_release_1_patch_1("runner_patch_line").await;
    let runner = database.runner();
    runner.upgrade_to("R1p3").await.unwrap();
    assert_eq!(database.count("SELECT count(*) FROM person WHERE email <> lower(email)").await, 0);

    // R1p3 was released after R2, so R2 itself cannot take this database.
    let error = runner.plan_to("R2").await.unwrap_err();
    assert!(matches!(error, Error::Plan(PlanError::MigrationsNotOnTargetLine { .. })), "{error}");

    let plan = runner.plan_to("R3").await.unwrap();
    let planned: Vec<&str> = plan.migrations_to_apply.iter().map(|migration| migration.as_str()).collect();
    assert_eq!(
        planned,
        ["0004_split_name", "0005_normalize_names", "0006_document_whitespace", "0009_display_name_index"]
    );
    assert_eq!(plan.skipped_migrations[0].migration.as_str(), "0008_lowercase_email");

    runner.upgrade_to("R3").await.unwrap();
    assert_eq!(runner.status().await.unwrap().release, exactly("R3"));
    assert_eq!(
        database.count("SELECT count(*) FROM migration_state WHERE migration_id = '0008_lowercase_email'").await,
        0
    );
    assert_invariants_and_seals(&database).await;
}

#[tokio::test]
async fn resume_continues_from_the_checkpoint() {
    let database = database_at_release_1_patch_1("runner_resume").await;

    let crashing =
        database.runner_with_fault(FaultInjector::fail_at(SPLIT_NAME, Direction::Up, FaultPoint::AfterBatch(2)));
    let result = crashing.upgrade().await;
    // The error says what the upgrade finished before the failure.
    let message = result.as_ref().unwrap_err().to_string();
    assert!(message.ends_with("(this command finished 0003_email_index before it)"), "{message}");
    assert!(
        matches!(&result, Err(Error::MigrationFailed { completed, .. }) if completed == &[MigrationId::new("0003_email_index")])
    );
    assert_simulated_crash(result, SPLIT_NAME, FaultPoint::AfterBatch(2));

    let runner = database.runner();
    let half_done = runner.status().await.unwrap().half_done.expect("half-done after the crash");
    assert_eq!(
        (half_done.migration, half_done.direction, half_done.phase),
        (SPLIT_NAME, Direction::Up, Phase::PreDone)
    );
    assert!(half_done.can_resume && half_done.can_abort && half_done.checkpoint.is_some());
    assert_eq!(database.count("SELECT count(*) FROM person WHERE first_name IS NOT NULL").await, 2000);

    // Upgrading again is refused until the half-done migration is resumed or aborted.
    assert!(matches!(runner.upgrade().await, Err(Error::HalfDone(_))));

    // Crash once more after one batch. Continuing from the checkpoint
    // processes rows 2001-2500; restarting from scratch would stay at 2000.
    let crashing_again =
        database.runner_with_fault(FaultInjector::fail_at(SPLIT_NAME, Direction::Up, FaultPoint::AfterBatch(1)));
    assert_simulated_crash(crashing_again.resume().await, SPLIT_NAME, FaultPoint::AfterBatch(1));
    assert_eq!(database.count("SELECT count(*) FROM person WHERE first_name IS NOT NULL").await, 2500);

    runner.resume().await.unwrap();
    assert!(!database.has_column("person", "full_name").await, "post phase ran");
    runner.upgrade().await.unwrap();
    assert_eq!(runner.status().await.unwrap().release, exactly("development"));
    assert_invariants_and_seals(&database).await;
}

#[tokio::test]
async fn abort_with_sql_returns_to_the_previous_state() {
    let database = database_at_release_1_patch_1("runner_abort_sql").await;
    let crashing =
        database.runner_with_fault(FaultInjector::fail_at(SPLIT_NAME, Direction::Up, FaultPoint::AfterBatch(1)));
    assert_simulated_crash(crashing.upgrade().await, SPLIT_NAME, FaultPoint::AfterBatch(1));

    let runner = database.runner();
    let aborted = runner.abort().await.unwrap();
    assert_eq!(aborted.migrations, [SPLIT_NAME]);

    let status = runner.status().await.unwrap();
    assert!(status.half_done.is_none());
    assert_eq!(status.release, exactly("R1p2"));
    assert!(database.has_column("person", "full_name").await);
    assert!(!database.has_column("person", "first_name").await);

    runner.upgrade().await.unwrap();
    assert_eq!(runner.status().await.unwrap().release, exactly("development"));
}

#[tokio::test]
async fn abort_with_undo_table_restores_names_even_when_interrupted() {
    let database = database_at_release_1_patch_1("runner_abort_undo").await;
    let crashing =
        database.runner_with_fault(FaultInjector::fail_at(NORMALIZE_NAMES, Direction::Up, FaultPoint::AfterBatch(2)));
    assert_simulated_crash(crashing.upgrade().await, NORMALIZE_NAMES, FaultPoint::AfterBatch(2));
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
    assert!(matches!(runner.resume().await, Err(Error::NotResumable(_))));

    runner.abort().await.unwrap();
    assert_eq!(database.count("SELECT count(*) FROM person WHERE first_name = 'aDA'").await, 625);
    assert!(!database.has_column("person", "display_name").await);
    assert!(!database.has_table("migration_undo_r2_0002").await);
    assert!(matches!(runner.status().await.unwrap().release, ReleaseMatch::Between { .. }));

    runner.upgrade().await.unwrap();
    assert_eq!(runner.status().await.unwrap().release, exactly("development"));
    assert_invariants_and_seals(&database).await;
}

#[tokio::test]
async fn power_loss_during_the_code_phase_can_be_resumed() {
    let database = database_at_release_1_patch_1("runner_power_loss").await;

    // Run the upgrade slowly in a task and drop it (closing its connection,
    // like a crashed process) once the first batch has committed.
    let slow =
        database.runner_with_fault(FaultInjector::delay_batches(SPLIT_NAME, Direction::Up, Duration::from_millis(400)));
    let task = tokio::spawn(async move { slow.upgrade().await });
    // Watch the table only once the runner has passed its maintenance check
    // (its second connection, to run the migration, comes after it): a
    // watching query running during the check counts as a session in use.
    database.wait_for_sessions(2).await;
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
    runner.upgrade().await.unwrap();
    assert_eq!(database.count("SELECT count(*) FROM person WHERE first_name IS NULL").await, 0);
    assert_invariants_and_seals(&database).await;
}

#[tokio::test]
async fn refuses_to_run_outside_maintenance_mode() {
    let database = TestDatabase::create("runner_maintenance").await;
    let _application = database.connect().await;

    let error = database.runner().upgrade().await.unwrap_err();
    assert!(matches!(error, Error::NotInMaintenanceMode { sessions: 1, .. }), "{error}");

    let disconnecting = database.runner_builder().disconnect_other_sessions(true).build().unwrap();
    assert_eq!(disconnecting.upgrade().await.unwrap().migrations.len(), 10);
}

#[tokio::test]
async fn ensure_ready_requires_or_runs_the_pending_migrations() {
    let database = TestDatabase::create("runner_ensure_ready").await;
    let runner = database.runner();

    let error = runner.ensure_ready(StartupPolicy::Require).await.unwrap_err();
    assert!(matches!(error, Error::NotReady { ref pending, .. } if pending.len() == 10), "{error}");
    assert!(!database.has_table("migration_state").await, "Require changes nothing");

    let outcome = runner.ensure_ready(StartupPolicy::Upgrade).await.unwrap();
    assert_eq!(outcome.migrations.len(), 10);
    assert!(runner.ensure_ready(StartupPolicy::Require).await.unwrap().migrations.is_empty());

    // Require reads only, so it works while the application is connected.
    let application = database.connect().await;
    runner.ensure_ready(StartupPolicy::Require).await.unwrap();
    database.close(application).await;
}

#[tokio::test]
async fn ensure_ready_uses_the_target_release_and_refuses_unusable_databases() {
    let database = TestDatabase::create("runner_ensure_ready_target").await;
    let error = database.runner_builder().target_release("R9").build().err().unwrap();
    assert!(matches!(error, Error::Plan(PlanError::UnknownRelease(_))), "{error}");

    // A build from the R1 release branch.
    let release_1 = database.runner_builder().target_release("R1p1").build().unwrap();
    release_1.ensure_ready(StartupPolicy::Upgrade).await.unwrap();
    assert_eq!(release_1.status().await.unwrap().release, exactly("R1p1"));
    release_1.ensure_ready(StartupPolicy::Require).await.unwrap();

    // The default target (everything the build contains) is further ahead.
    let error = database.runner().ensure_ready(StartupPolicy::Require).await.unwrap_err();
    assert!(matches!(error, Error::NotReady { target, .. } if target.as_str() == "development"), "{error}");

    // A development database is past R3: an R3 build must not use it.
    database.runner().ensure_ready(StartupPolicy::Upgrade).await.unwrap();
    let release_3 = database.runner_builder().target_release("R3").build().unwrap();
    let error = release_3.ensure_ready(StartupPolicy::Require).await.unwrap_err();
    assert!(matches!(error, Error::Plan(PlanError::DatabaseAhead { .. })), "{error}");
}

#[tokio::test]
async fn ensure_ready_refuses_a_half_done_migration() {
    let database = database_at_release_1_patch_1("runner_ensure_ready_half_done").await;
    let failing =
        database.runner_with_fault(FaultInjector::fail_at(SPLIT_NAME, Direction::Up, FaultPoint::AfterBatch(1)));
    assert_simulated_crash(failing.upgrade().await, SPLIT_NAME, FaultPoint::AfterBatch(1));

    for policy in [StartupPolicy::Require, StartupPolicy::Upgrade] {
        let error = database.runner().ensure_ready(policy).await.unwrap_err();
        assert!(matches!(error, Error::HalfDone(_)), "{policy:?}: {error}");
    }
}

#[tokio::test]
async fn ensure_ready_reports_a_run_in_progress_instead_of_a_half_done_migration() {
    let database = database_at_release_1_patch_1("runner_ensure_ready_running").await;
    let slow =
        database.runner_with_fault(FaultInjector::delay_batches(SPLIT_NAME, Direction::Up, Duration::from_millis(400)));
    let upgrade = tokio::spawn(async move { slow.upgrade().await });
    // Watched from the administration database until the run has its own
    // connection to the target, i.e. has passed the maintenance check
    // (a watcher on the target would make that check refuse).
    use sqlx_schema::sqlx::Connection;
    let mut watcher = sqlx_schema::sqlx::PgConnection::connect_with(&database.server().administration()).await.unwrap();
    let started = Instant::now();
    while sqlx_schema::sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_stat_activity WHERE datname = $1 AND application_name = $2",
    )
    .bind(database.connect_options().get_database().unwrap())
    .bind(sqlx_schema::RUNNER_APPLICATION_NAME)
    .fetch_one(&mut watcher)
    .await
    .unwrap()
        == 0
    {
        assert!(!upgrade.is_finished() && started.elapsed() < Duration::from_secs(20), "the upgrade never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    watcher.close().await.unwrap();
    let runner = database.runner();

    assert!(runner.status().await.unwrap().run_in_progress);
    let error = runner.ensure_ready(StartupPolicy::Require).await.unwrap_err();
    assert!(matches!(error, Error::RunInProgress { .. }), "{error}");
    // A second run is refused and told who holds the lock.
    let error = runner.upgrade().await.unwrap_err();
    assert!(
        matches!(&error, Error::LockHeld { holder: Some(holder), .. } if holder.application_name == sqlx_schema::RUNNER_APPLICATION_NAME),
        "{error}"
    );
    assert!(error.to_string().contains("held by process"), "{error}");

    upgrade.await.unwrap().unwrap();
    assert!(!runner.status().await.unwrap().run_in_progress);
    runner.ensure_ready(StartupPolicy::Require).await.unwrap();
}

#[tokio::test]
async fn someone_holding_the_run_lock_does_not_stop_a_ready_database() {
    use sqlx_schema::sqlx::Connection;
    let database = TestDatabase::create("runner_lock_squatter").await;
    let runner = database.runner();
    runner.upgrade_to("R2").await.unwrap();
    // Any role that can connect can take the lock; here it is just held.
    let mut squatter = database.connect().await;
    sqlx_schema::sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(runner.lock_key())
        .execute(&mut squatter)
        .await
        .unwrap();

    let r2 = database.runner_builder().target_release("R2").build().unwrap();
    let outcome = r2.ensure_ready(StartupPolicy::Require).await.unwrap();
    assert_eq!(outcome.warnings, [sqlx_schema::Warning::RunLockHeld]);
    // Behind its build, a database with a run (apparently) going on waits.
    let error = runner.ensure_ready(StartupPolicy::Require).await.unwrap_err();
    assert!(matches!(error, Error::RunInProgress { .. }), "{error}");
    // A changed released migration is reported as such, not hidden behind
    // the run lock: no run can make that database ready.
    sqlx_schema::sqlx::query("UPDATE migration_state SET checksum = '\\x00' WHERE migration_id = '0001_create_person'")
        .execute(&mut squatter)
        .await
        .unwrap();
    for runner in [&r2, &runner] {
        let error = runner.ensure_ready(StartupPolicy::Require).await.unwrap_err();
        assert!(matches!(error, Error::ChangedReleasedMigrations(_)), "{error}");
    }
    squatter.close().await.unwrap();
}

#[tokio::test]
async fn not_ready_keeps_the_warnings() {
    let database = TestDatabase::create("runner_not_ready_warnings").await;
    let development = database.runner_builder().target_release("development").build().unwrap();
    development.upgrade().await.unwrap();
    let mut connection = database.connect().await;
    sqlx_schema::sqlx::query("UPDATE migration_state SET checksum = '\\x00' WHERE migration_id = '0010_add_phone'")
        .execute(&mut connection)
        .await
        .unwrap();
    database.close(connection).await;
    development.revert(1).await.unwrap();

    let error = development.ensure_ready(StartupPolicy::Require).await.unwrap_err();
    assert!(
        matches!(error, Error::NotReady { ref pending, ref warnings, .. } if pending.len() == 1 && warnings.len() == 1),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_client_calling_itself_sqlx_schema_still_counts_as_another_session() {
    use sqlx_schema::sqlx::Connection;
    let database = TestDatabase::create("runner_maintenance_name").await;
    let impostor_options = database.connect_options().application_name(sqlx_schema::RUNNER_APPLICATION_NAME);
    let mut impostor = sqlx_schema::sqlx::PgConnection::connect_with(&impostor_options).await.unwrap();
    let transaction = impostor.begin().await.unwrap();

    let error = database.runner().upgrade().await.unwrap_err();
    assert!(matches!(error, Error::NotInMaintenanceMode { sessions: 1, .. }), "{error}");
    transaction.rollback().await.unwrap();
    database.close(impostor).await;
}

#[tokio::test]
async fn changed_development_migrations_warn_and_changed_released_migrations_block() {
    let database = TestDatabase::create("runner_checksums").await;
    let runner = database.runner();
    runner.upgrade_to("development").await.unwrap();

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

    change_checksum("0010_add_phone").await;
    let outcome = runner.upgrade_to("development").await.unwrap();
    assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);

    change_checksum("0002_add_email").await;
    let error = runner.upgrade_to("development").await.unwrap_err();
    assert!(
        matches!(error, Error::ChangedReleasedMigrations(ref migrations) if migrations[0].migration.as_str() == "0002_add_email"),
        "{error}"
    );
    assert_eq!(runner.status().await.unwrap().changed_migrations.len(), 2);
}

#[tokio::test]
async fn downgrade_reverts_to_an_earlier_release_or_refuses_without_changes() {
    let database = TestDatabase::create("runner_downgrade").await;
    let runner = database.runner();
    runner.upgrade_to("development").await.unwrap();

    let plan = runner.plan_downgrade_to("R3").await.unwrap();
    assert_eq!(plan.migrations_to_revert, [MigrationId::new("0011_phone_index"), MigrationId::new("0010_add_phone")]);
    let outcome = runner.downgrade_to("R3").await.unwrap();
    assert_eq!(outcome.migrations, plan.migrations_to_revert);
    assert_eq!(runner.status().await.unwrap().release, exactly("R3"));
    assert!(!database.has_column("person", "phone").await);
    assert!(runner.downgrade_to("R3").await.unwrap().migrations.is_empty());

    // 0008 has no down files, so R2 is out of reach; nothing is reverted.
    let error = runner.downgrade_to("R2").await.unwrap_err();
    assert!(matches!(error, Error::Plan(PlanError::IrreversibleMigrations { .. })), "{error}");
    let error = runner.downgrade_to("R1p3").await.unwrap_err();
    assert!(matches!(error, Error::Plan(PlanError::NotBelowDatabase { .. })), "{error}");
    assert_eq!(runner.status().await.unwrap().release, exactly("R3"));

    let at_release_1_patch_2 = TestDatabase::create("runner_downgrade_patch").await;
    let runner = at_release_1_patch_2.runner();
    runner.upgrade_to("R1p2").await.unwrap();
    let outcome = runner.downgrade_to("R1").await.unwrap();
    assert_eq!(outcome.migrations, [MigrationId::new("0003_email_index"), MigrationId::new("0002_add_email")]);
    assert_eq!(runner.status().await.unwrap().release, exactly("R1"));
}

#[tokio::test]
async fn plan_change_to_a_backport_the_database_came_through_is_a_downgrade() {
    let database = database_at_release_1_patch_1("runner_plan_change").await;
    let runner = database.runner();
    runner.upgrade_to("R1p3").await.unwrap();
    runner.upgrade_to("R3").await.unwrap();
    assert!(
        matches!(runner.plan_change_to("R3").await.unwrap(), sqlx_schema::MigrationPlan::Upgrade(plan) if plan.is_empty())
    );
    // Back to R1p3 is a downgrade (refused here: 0006 has no down files),
    // not "another release line".
    let error = runner.plan_change_to("R1p3").await.unwrap_err();
    assert!(matches!(error, Error::Plan(PlanError::IrreversibleMigrations { .. })), "{error}");
}

#[tokio::test]
async fn revert_takes_newest_migrations_first_and_refuses_irreversible_migrations() {
    let database = TestDatabase::create("runner_revert").await;
    let runner = database.runner();
    runner.upgrade_to("development").await.unwrap();

    let reverted = runner.revert(2).await.unwrap();
    assert_eq!(reverted.migrations, [MigrationId::new("0011_phone_index"), MigrationId::new("0010_add_phone")]);
    assert_eq!(runner.status().await.unwrap().release, exactly("R3"));
    assert!(!database.has_column("person", "phone").await);

    runner.revert(1).await.unwrap();
    assert_eq!(runner.status().await.unwrap().release, exactly("R2p1"));

    let error = runner.revert(1).await.unwrap_err();
    assert!(
        matches!(error, Error::NotReversible(migration) if migration.as_str() == "0008_lowercase_email"),
        "{error}"
    );
}
