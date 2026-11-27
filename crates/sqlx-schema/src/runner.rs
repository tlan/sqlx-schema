//! The runner applies, reverts, resumes and aborts migrations on a real
//! database in maintenance mode.

use std::fmt;
use std::sync::Arc;

use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, PgConnection};

use crate::catalog::MigrationCatalog;
use crate::error::Error;
use crate::executor::MigrationExecutor;
use crate::migration::{Direction, MigrationId, Phase};
use crate::migration_code::FaultInjector;
use crate::plan::{AppliedMigrationSet, PlanError, ReleaseMatch, UpgradePlan};
use crate::release::{ReleaseKind, ReleaseName};
use crate::server_version::check_server_version;
use crate::state::{MigrationStateRecord, StateTables};

/// How the runner connects and behaves.
#[derive(Clone, Debug)]
pub struct RunnerOptions {
    /// Database used for the run lock (default `postgres`).
    pub administration_database: String,
    /// Terminate other sessions on the target database instead of refusing.
    pub disconnect_other_sessions: bool,
    /// Simulated crashes, for verification and tests only.
    pub fault_injector: Option<Arc<FaultInjector>>,
    /// How long a migration statement may wait for a lock before it fails
    /// (`lock_timeout`), so a session left idle in a transaction makes the
    /// run fail instead of hanging, with the application's queries queued
    /// behind it. Limits only waiting, not how long statements run. `None`
    /// waits indefinitely. Default 60 seconds.
    pub lock_timeout: Option<std::time::Duration>,
}

impl Default for RunnerOptions {
    fn default() -> Self {
        RunnerOptions {
            administration_database: "postgres".to_owned(),
            disconnect_other_sessions: false,
            fault_injector: None,
            lock_timeout: Some(std::time::Duration::from_secs(60)),
        }
    }
}

/// A migration that started a direction but did not finish it.
#[derive(Clone, Debug)]
pub struct HalfDoneMigration {
    /// The half-done migration.
    pub migration: MigrationId,
    /// The direction it was running.
    pub direction: Direction,
    /// The last phase that committed (never `PostDone`).
    pub phase: Phase,
    /// The last checkpoint the code saved, if any.
    pub checkpoint: Option<serde_json::Value>,
    /// `resume` is possible: the direction is resumable and no abort started.
    pub can_resume: bool,
    /// `abort` is possible: the direction is abortable.
    pub can_abort: bool,
}

impl fmt::Display for HalfDoneMigration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "migration {} {} ({})", self.migration, self.direction, self.phase)
    }
}

/// An applied migration whose SQL changed after it was applied.
#[derive(Clone, Debug)]
pub struct ChangedMigration {
    /// The changed migration.
    pub migration: MigrationId,
    /// The release that adds it.
    pub release: ReleaseName,
    /// Released (blocks runs) or development (only warns).
    pub release_kind: ReleaseKind,
}

/// Everything the state tables say about a database.
#[derive(Clone, Debug)]
pub struct DatabaseStatus {
    /// Which release the applied migrations correspond to.
    pub release: ReleaseMatch,
    /// Applied migrations in the order they completed.
    pub applied_migrations: Vec<MigrationId>,
    /// The applied migrations as a set, for planning.
    pub applied: AppliedMigrationSet,
    /// The migration that started a direction but did not finish, if any.
    pub half_done: Option<HalfDoneMigration>,
    /// Applied or half-done migrations whose SQL changed since.
    pub changed_migrations: Vec<ChangedMigration>,
}

impl DatabaseStatus {
    /// Refuse changes when released migrations changed; returns warnings for
    /// changed development migrations.
    fn check_checksums(&self) -> Result<Vec<String>, Error> {
        let released: Vec<String> = self
            .changed_migrations
            .iter()
            .filter(|changed| changed.release_kind == ReleaseKind::Released)
            .map(|changed| format!("{} ({})", changed.migration, changed.release))
            .collect();
        if !released.is_empty() {
            return Err(Error::ChangedReleasedMigrations(released));
        }
        Ok(self
            .changed_migrations
            .iter()
            .map(|changed| {
                format!(
                    "development migration {} changed after it was applied; consider recreating this database",
                    changed.migration
                )
            })
            .collect())
    }

    /// Checks before applying or reverting: nothing half-done, no changed
    /// released migrations.
    fn ready_for_changes(&self) -> Result<Vec<String>, Error> {
        if let Some(half_done) = &self.half_done {
            return Err(Error::HalfDone(half_done.clone()));
        }
        self.check_checksums()
    }
}

/// Result of a command that ran migrations.
#[derive(Clone, Debug, Default)]
pub struct RunOutcome {
    /// The migrations the command ran, in order.
    pub migrations: Vec<MigrationId>,
    /// Problems that did not stop the run, e.g. changed development migrations.
    pub warnings: Vec<String>,
}

/// `application_name` of the runner's own connections. The maintenance
/// check ignores them: a session of an earlier command may still be closing,
/// and concurrent runners are already excluded by the advisory lock.
pub const RUNNER_APPLICATION_NAME: &str = "sqlx-schema";

/// Connections held while a command changes the database.
struct MaintenanceSession {
    /// Holds the run lock for as long as it is open.
    administration: PgConnection,
    lock_key: i64,
    target: PgConnection,
}

impl MaintenanceSession {
    /// Release the lock explicitly (closing alone releases it only once the
    /// server process has exited, which a following command could race),
    /// then close both connections. Errors are ignored: the server ends the
    /// session and its lock either way.
    async fn close(mut self) {
        let _ = self.target.close().await;
        let _ =
            sqlx::query("SELECT pg_advisory_unlock($1)").bind(self.lock_key).execute(&mut self.administration).await;
        let _ = self.administration.close().await;
    }
}

/// TCP keepalives from the server's side, so a NAT or load balancer does not
/// drop a connection that sits idle for hours: the administration
/// connection holds the run lock while migrations run on the target, and
/// losing it would release the lock silently. Ignored on Unix sockets.
async fn keep_alive(connection: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::raw_sql("SET tcp_keepalives_idle = 60; SET tcp_keepalives_interval = 10; SET tcp_keepalives_count = 6;")
        .execute(&mut *connection)
        .await?;
    Ok(())
}

/// Applies the catalog's migrations to one database.
pub struct Runner {
    catalog: Arc<MigrationCatalog>,
    target: PgConnectOptions,
    database_name: String,
    options: RunnerOptions,
}

/// Builds a [`Runner`]:
///
/// ```no_run
/// # use std::sync::Arc;
/// # use std::time::Duration;
/// # use sqlx_schema::sqlx::postgres::PgConnectOptions;
/// # use sqlx_schema::{Error, MigrationCatalog, Runner};
/// # async fn example(catalog: Arc<MigrationCatalog>, connect_options: PgConnectOptions) -> Result<(), Error> {
/// let runner = Runner::builder(catalog, connect_options)
///     .lock_timeout(Some(Duration::from_secs(10)))
///     .disconnect_other_sessions(true)
///     .build()?;
/// runner.upgrade(None).await?;
/// # Ok(())
/// # }
/// ```
#[must_use]
pub struct RunnerBuilder {
    catalog: Arc<MigrationCatalog>,
    target: PgConnectOptions,
    options: RunnerOptions,
}

impl RunnerBuilder {
    /// Replace every option at once.
    pub fn options(mut self, options: RunnerOptions) -> Self {
        self.options = options;
        self
    }

    /// The database holding the run lock (default `postgres`).
    pub fn administration_database(mut self, database: impl Into<String>) -> Self {
        self.options.administration_database = database.into();
        self
    }

    /// Terminate other client sessions instead of refusing to run.
    pub fn disconnect_other_sessions(mut self, disconnect: bool) -> Self {
        self.options.disconnect_other_sessions = disconnect;
        self
    }

    /// How long a statement may wait for a lock (`None` waits indefinitely).
    pub fn lock_timeout(mut self, timeout: Option<std::time::Duration>) -> Self {
        self.options.lock_timeout = timeout;
        self
    }

    /// Simulate crashes (verification and tests only).
    pub fn fault_injector(mut self, injector: Arc<FaultInjector>) -> Self {
        self.options.fault_injector = Some(injector);
        self
    }

    /// The runner. The connection options must name the database to migrate.
    pub fn build(self) -> Result<Runner, Error> {
        let database_name = self
            .target
            .get_database()
            .ok_or_else(|| Error::refused("the connection options name no database"))?
            .to_owned();
        let target = self.target.application_name(RUNNER_APPLICATION_NAME);
        Ok(Runner { catalog: self.catalog, target, database_name, options: self.options })
    }
}

impl Runner {
    /// Start building a runner for `catalog` on the database `target` names,
    /// with [`RunnerOptions::default`].
    pub fn builder(catalog: Arc<MigrationCatalog>, target: PgConnectOptions) -> RunnerBuilder {
        RunnerBuilder { catalog, target, options: RunnerOptions::default() }
    }

    /// The catalog this runner plans with.
    pub fn catalog(&self) -> &Arc<MigrationCatalog> {
        &self.catalog
    }

    /// The target database's name (also the advisory lock's key).
    pub fn database_name(&self) -> &str {
        &self.database_name
    }

    /// Options for connecting to the target database, with the runner's
    /// `application_name`.
    pub fn connect_options(&self) -> &PgConnectOptions {
        &self.target
    }

    /// Stable 64-bit key for the advisory lock, derived from the database name.
    fn lock_key(&self) -> i64 {
        const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
        const FNV_PRIME: u64 = 0x0100_0000_01b3;
        let hash = "sqlx-schema:"
            .bytes()
            .chain(self.database_name.bytes())
            .fold(FNV_OFFSET_BASIS, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME));
        i64::from_ne_bytes(hash.to_ne_bytes())
    }

    /// Take the run lock and make sure nothing else uses the database.
    async fn open_maintenance_session(&self) -> Result<MaintenanceSession, Error> {
        let administration_options = self.target.clone().database(&self.options.administration_database);
        let mut administration = PgConnection::connect_with(&administration_options).await?;
        check_server_version(&mut administration).await?;
        keep_alive(&mut administration).await?;

        let lock_key = self.lock_key();
        let locked: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_lock($1)").bind(lock_key).fetch_one(&mut administration).await?;
        if !locked {
            let _ = administration.close().await;
            return Err(Error::LockHeld(self.database_name.clone()));
        }
        match self.prepare_target(&mut administration).await {
            Ok(target) => Ok(MaintenanceSession { administration, lock_key, target }),
            Err(error) => {
                // Release the lock now: dropping the connection releases it
                // only when the server process exits, which a retry could race.
                let _ = sqlx::query("SELECT pg_advisory_unlock($1)").bind(lock_key).execute(&mut administration).await;
                let _ = administration.close().await;
                Err(error)
            }
        }
    }

    /// With the run lock held: make sure no other client uses the database
    /// (or disconnect them), then connect to it and create the bookkeeping
    /// tables.
    async fn prepare_target(&self, administration: &mut PgConnection) -> Result<PgConnection, Error> {
        // Only client sessions count. Autovacuum workers and extension
        // background workers (e.g. timescaledb's scheduler) connect to the
        // database on their own; they are not the application, cannot be
        // terminated by a non-superuser, and must not block maintenance.
        let sessions: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = $1 AND pid <> pg_backend_pid() AND application_name <> $2
               AND backend_type = 'client backend'",
        )
        .bind(&self.database_name)
        .bind(RUNNER_APPLICATION_NAME)
        .fetch_one(&mut *administration)
        .await?;
        if sessions > 0 {
            if !self.options.disconnect_other_sessions {
                return Err(Error::NotInMaintenanceMode { database: self.database_name.clone(), sessions });
            }
            // The same sessions the check counted: not the runner's own
            // (another operator's `status` may be reading).
            sqlx::query(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
                 WHERE datname = $1 AND pid <> pg_backend_pid() AND application_name <> $2
                   AND backend_type = 'client backend'",
            )
            .bind(&self.database_name)
            .bind(RUNNER_APPLICATION_NAME)
            .execute(&mut *administration)
            .await?;
        }

        let mut target = PgConnection::connect_with(&self.target).await?;
        keep_alive(&mut target).await?;
        let lock_timeout = self.options.lock_timeout.map_or(0, |timeout| timeout.as_millis());
        sqlx::query("SELECT set_config('lock_timeout', $1, false)")
            .bind(lock_timeout.to_string())
            .execute(&mut target)
            .await?;
        StateTables::create(&mut target).await?;
        Ok(target)
    }

    /// Read the state without locking or changing anything.
    pub async fn status(&self) -> Result<DatabaseStatus, Error> {
        let mut connection = PgConnection::connect_with(&self.target).await?;
        check_server_version(&mut connection).await?;
        let has_state_table: bool =
            sqlx::query_scalar("SELECT to_regclass('migration_state') IS NOT NULL").fetch_one(&mut connection).await?;
        if !has_state_table {
            let _ = connection.close().await;
            return Ok(DatabaseStatus {
                release: ReleaseMatch::Empty,
                applied_migrations: Vec::new(),
                applied: AppliedMigrationSet::default(),
                half_done: None,
                changed_migrations: Vec::new(),
            });
        }
        let status = self.read_status(&mut connection).await;
        let _ = connection.close().await;
        status
    }

    async fn read_status(&self, connection: &mut PgConnection) -> Result<DatabaseStatus, Error> {
        let records = StateTables::load_all(connection).await?;
        let completion_order = StateTables::completion_order(connection).await?;

        let applied_records: Vec<&MigrationStateRecord> = records.iter().filter(|record| record.is_applied()).collect();
        let applied = AppliedMigrationSet::from_database_ids(
            &self.catalog,
            applied_records.iter().map(|record| record.migration_id.as_str()),
        );

        let mut applied_migrations: Vec<MigrationId> = completion_order
            .iter()
            .filter_map(|id| self.catalog.find_migration(id))
            .map(|migration| migration.id)
            .filter(|migration| applied.contains(*migration))
            .collect();
        for migration in applied.known_migrations() {
            if !applied_migrations.contains(&migration) {
                applied_migrations.push(migration);
            }
        }

        let half_done = self.find_half_done(&records)?;
        let changed_migrations = records
            .iter()
            .filter(|record| record.is_applied() || record.phase.is_partial())
            .filter_map(|record| self.catalog.find_migration(&record.migration_id).map(|migration| (record, migration)))
            .filter(|(record, migration)| record.checksum != migration.checksum.as_bytes())
            .map(|(_, migration)| ChangedMigration {
                migration: migration.id,
                release: migration.release,
                release_kind: self.catalog.tree().release(migration.release).kind,
            })
            .collect();

        Ok(DatabaseStatus {
            release: ReleaseMatch::identify(&self.catalog, &applied),
            applied_migrations,
            applied,
            half_done,
            changed_migrations,
        })
    }

    fn find_half_done(&self, records: &[MigrationStateRecord]) -> Result<Option<HalfDoneMigration>, Error> {
        let partial: Vec<&MigrationStateRecord> = records.iter().filter(|record| record.phase.is_partial()).collect();
        let record = match partial.as_slice() {
            [] => return Ok(None),
            [record] => *record,
            many => {
                let names: Vec<&str> = many.iter().map(|record| record.migration_id.as_str()).collect();
                return Err(Error::InconsistentState(format!(
                    "more than one half-done migration: {}",
                    names.join(", ")
                )));
            }
        };
        let migration = self.catalog.find_migration(&record.migration_id).ok_or_else(|| {
            Error::InconsistentState(format!("half-done migration {} is unknown to this release", record.migration_id))
        })?;
        let mode = migration.mode(record.direction);
        Ok(Some(HalfDoneMigration {
            migration: migration.id,
            direction: record.direction,
            phase: record.phase,
            checkpoint: record.checkpoint.clone(),
            can_resume: record.phase != Phase::Aborting && mode.is_resumable(),
            can_abort: mode.is_abortable(),
        }))
    }

    /// The release to upgrade to: `name`, or the main head.
    pub fn resolve_target(&self, name: Option<&str>) -> Result<ReleaseName, Error> {
        match name {
            None => Ok(self.catalog.tree().main_head()),
            Some(name) => self
                .catalog
                .find_release(name)
                .ok_or_else(|| Error::Plan(crate::plan::PlanError::UnknownRelease(name.to_owned()))),
        }
    }

    /// The plan to `target` (default: main head), without running it.
    pub async fn plan(&self, target: Option<&str>) -> Result<UpgradePlan, Error> {
        let target = self.resolve_target(target)?;
        let status = self.status().await?;
        Ok(UpgradePlan::compute(&self.catalog, &status.applied, target)?)
    }

    fn executor(&self, migration: MigrationId) -> MigrationExecutor {
        MigrationExecutor::new(*self.catalog.migration(migration), self.options.fault_injector.clone())
    }

    /// Bring the database to `target` (default: main head).
    pub async fn upgrade(&self, target: Option<&str>) -> Result<RunOutcome, Error> {
        let target = self.resolve_target(target)?;
        let mut session = self.open_maintenance_session().await?;
        let result = self.upgrade_in_session(&mut session, target).await;
        session.close().await;
        result
    }

    async fn upgrade_in_session(
        &self,
        session: &mut MaintenanceSession,
        target: ReleaseName,
    ) -> Result<RunOutcome, Error> {
        let status = self.read_status(&mut session.target).await?;
        let warnings = status.ready_for_changes()?;
        let plan = UpgradePlan::compute(&self.catalog, &status.applied, target)?;

        let mut outcome = RunOutcome { migrations: Vec::new(), warnings };
        for migration in plan.migrations_to_apply {
            self.executor(migration).run(&mut session.target, Direction::Up).await?;
            outcome.migrations.push(migration);
        }
        Ok(outcome)
    }

    /// Revert the last `count` applied migrations, newest first.
    pub async fn revert(&self, count: usize) -> Result<RunOutcome, Error> {
        let mut session = self.open_maintenance_session().await?;
        let result = self.revert_in_session(&mut session, count).await;
        session.close().await;
        result
    }

    async fn revert_in_session(&self, session: &mut MaintenanceSession, count: usize) -> Result<RunOutcome, Error> {
        let status = self.read_status(&mut session.target).await?;
        let warnings = status.ready_for_changes()?;
        // A newer release ran here: its migrations are the newest, and this
        // binary cannot revert them, so reverting its own would skip them.
        let unknown: Vec<String> = status.applied.migrations_not_in_catalog().map(str::to_owned).collect();
        if !unknown.is_empty() {
            return Err(PlanError::MigrationsNotInCatalog(unknown).into());
        }

        let mut outcome = RunOutcome { migrations: Vec::new(), warnings };
        for migration in status.applied_migrations.iter().rev().take(count) {
            self.executor(*migration).run(&mut session.target, Direction::Down).await?;
            outcome.migrations.push(*migration);
        }
        Ok(outcome)
    }

    /// Finish the half-done migration from its last committed phase (the code
    /// continues from its checkpoint). Does not apply further migrations.
    pub async fn resume(&self) -> Result<HalfDoneMigration, Error> {
        let mut session = self.open_maintenance_session().await?;
        let result = self.resume_in_session(&mut session).await;
        session.close().await;
        result
    }

    async fn resume_in_session(&self, session: &mut MaintenanceSession) -> Result<HalfDoneMigration, Error> {
        let status = self.read_status(&mut session.target).await?;
        status.check_checksums()?;
        let half_done = status.half_done.ok_or_else(|| Error::refused("nothing to resume"))?;
        if !half_done.can_resume {
            let reason = if half_done.phase == Phase::Aborting {
                "an abort has started"
            } else {
                "it is not configured as resumable"
            };
            return Err(Error::refused(format!("{half_done} cannot be resumed because {reason}; run abort")));
        }
        self.executor(half_done.migration).run(&mut session.target, half_done.direction).await?;
        Ok(half_done)
    }

    /// Undo the half-done migration, returning to the state before it started.
    pub async fn abort(&self) -> Result<HalfDoneMigration, Error> {
        let mut session = self.open_maintenance_session().await?;
        let result = self.abort_in_session(&mut session).await;
        session.close().await;
        result
    }

    async fn abort_in_session(&self, session: &mut MaintenanceSession) -> Result<HalfDoneMigration, Error> {
        let status = self.read_status(&mut session.target).await?;
        // The abort runs this build's abort file and code, so like resume it
        // refuses when released migrations changed since they ran.
        status.check_checksums()?;
        let half_done = status.half_done.ok_or_else(|| Error::refused("nothing to abort"))?;
        if !half_done.can_abort {
            return Err(Error::refused(format!("{half_done} is not configured as abortable; run resume")));
        }
        self.executor(half_done.migration).abort(&mut session.target, half_done.direction).await?;
        Ok(half_done)
    }

    /// Record the database as being exactly at `release`. Only call this
    /// after verifying that the schema matches (see `Verifier::stamp`).
    pub(crate) async fn write_stamp(&self, release: ReleaseName) -> Result<(), Error> {
        let mut session = self.open_maintenance_session().await?;
        let result = self.write_stamp_in_session(&mut session, release).await;
        session.close().await;
        result
    }

    async fn write_stamp_in_session(
        &self,
        session: &mut MaintenanceSession,
        release: ReleaseName,
    ) -> Result<(), Error> {
        let status = self.read_status(&mut session.target).await?;
        if let Some(half_done) = status.half_done {
            return Err(Error::HalfDone(half_done));
        }
        let lineage = self.catalog.tree().lineage(release);
        let applied = lineage.iter().map(|migration| self.catalog.migration(*migration));
        let mut transaction = session.target.begin().await?;
        StateTables::replace_with_applied(&mut transaction, applied).await?;
        transaction.commit().await?;
        Ok(())
    }
}
