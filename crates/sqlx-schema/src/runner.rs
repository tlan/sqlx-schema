//! The runner applies, reverts, resumes and aborts migrations on a real
//! database in maintenance mode.

use std::fmt;
use std::sync::Arc;

use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, PgConnection};

use crate::catalog::MigrationCatalog;
use crate::error::{Error, LockHolder};
use crate::executor::MigrationExecutor;
use crate::migration::{Direction, MigrationId, Phase};
use crate::migration_code::FaultInjector;
use crate::plan::{AppliedMigrationSet, DowngradePlan, MigrationPlan, PlanError, ReleaseMatch, UpgradePlan};
use crate::release::{ReleaseKind, ReleaseName};
use crate::schema::{DatabaseSchema, SchemaComparison};
use crate::schema_check::{SchemaCheck, SchemaCheckMoment, SchemaVerification};
use crate::server_version::check_server_version;
use crate::state::{DirectionState, MigrationEvent, MigrationStateRecord, StateTables};

/// How the runner connects and behaves. Build it with
/// `RunnerOptions { field: value, ..Default::default() }` (or the
/// [`RunnerBuilder`] setters): later versions may add fields.
#[derive(Clone, Debug)]
pub struct RunnerOptions {
    /// Terminate other sessions on the target database instead of refusing.
    pub disconnect_other_sessions: bool,
    /// Simulated crashes, for verification and tests only.
    #[doc(hidden)]
    pub fault_injector: Option<Arc<FaultInjector>>,
    /// How long a migration statement may wait for a lock before it fails
    /// (`lock_timeout`), so a session left idle in a transaction makes the
    /// run fail instead of hanging, with the application's queries queued
    /// behind it. Limits only waiting, not how long statements run. `None`
    /// waits indefinitely. Default 60 seconds.
    pub lock_timeout: Option<std::time::Duration>,
    /// The release this build expects, used when a command names none
    /// ([`Runner::upgrade`], [`Runner::plan`], [`Runner::ensure_ready`]).
    /// `None` (the default) means everything the build contains: the
    /// development migrations when there are any, otherwise the newest
    /// release (the main head). Set it only to build an older release on
    /// purpose, e.g. `"R1p3"`; an unknown name fails [`RunnerBuilder::build`].
    pub target_release: Option<String>,
    /// Compare the database's schema with its release's expected schema
    /// before an upgrade (and when [`Runner::ensure_ready`] finds it ready),
    /// catching changes made outside the migrations. Default: not checked.
    pub schema_check_before_upgrade: SchemaCheck,
    /// Compare the schema with the target release's expected schema after
    /// an upgrade. Default: not checked.
    pub schema_check_after_upgrade: SchemaCheck,
}

impl Default for RunnerOptions {
    fn default() -> Self {
        RunnerOptions {
            disconnect_other_sessions: false,
            fault_injector: None,
            lock_timeout: Some(std::time::Duration::from_secs(60)),
            target_release: None,
            schema_check_before_upgrade: SchemaCheck::NotChecked,
            schema_check_after_upgrade: SchemaCheck::NotChecked,
        }
    }
}

/// What [`Runner::ensure_ready`] does when the database is not at the
/// runner's target release yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StartupPolicy {
    /// Change nothing: fail with [`Error::NotReady`] when migrations are
    /// pending. For applications whose migrations run in a separate
    /// deployment step, with the application stopped.
    Require,
    /// Run the pending migrations in maintenance mode, as
    /// [`Runner::upgrade`] does. Only works when nothing else is connected
    /// to the database (one instance, started before its connection pool).
    Upgrade,
}

/// A migration that started a direction but did not finish it.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct HalfDoneMigration {
    /// The half-done migration.
    pub migration: MigrationId,
    /// The direction it was running.
    pub direction: Direction,
    /// The last phase that committed (never `PostDone`).
    pub phase: Phase,
    /// The last checkpoint the code saved, if any.
    pub checkpoint: Option<serde_json::Value>,
    /// `resume` is possible: no abort started, and it stopped between SQL
    /// files and no code is half-done, or the direction is resumable.
    pub can_resume: bool,
    /// `abort` is possible: the direction is abortable and no post file
    /// committed (see [`Phase::can_abort`]) and the run did not start the
    /// statement of a post file that runs outside a transaction.
    pub can_abort: bool,
}

impl fmt::Display for HalfDoneMigration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "migration {} {} ({})", self.migration, self.direction, self.phase)
    }
}

/// An applied migration whose SQL changed after it was applied.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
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
#[non_exhaustive]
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
    /// Another process holds the run lock: an upgrade (or another command
    /// that changes the database) is running, so a half-done migration may
    /// just be in progress. Only [`Runner::status`] fills it in.
    pub run_in_progress: bool,
    /// Why the state tables could not be trusted for changes (see
    /// [`StateTables::check_trusted`]); every command that changes the
    /// database refuses them. Only [`Runner::status`] fills it in: reading
    /// is allowed (an application's role does not own the tables), with
    /// these as warnings.
    pub untrusted_state_tables: Vec<String>,
    /// Squashed migrations recognised in place of the migrations they
    /// replaced, which the database ran (they count as applied; the next
    /// command that changes the database records them).
    pub recognised_squashes: Vec<RecognisedSquash>,
}

/// A squashed migration whose replaced migrations a database ran, which
/// therefore counts as applied.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecognisedSquash {
    /// The squashed migration.
    pub migration: MigrationId,
    /// The migrations it replaced, as the database recorded them.
    pub replaced: Vec<String>,
}

impl DatabaseStatus {
    /// Why this build cannot upgrade, downgrade or revert the database when
    /// it ran migrations this build does not know, with what to do: a newer
    /// build ([`PlanError::MigrationsNotInCatalog`], which also suggests
    /// `stamp` when the build knows none of them), or an older one first
    /// when this build squashed or retired them together with migrations
    /// the database never ran ([`PlanError::ReplacedWithUnrunMigrations`]).
    /// `None` when it knows them all.
    pub fn unknown_migrations(&self) -> Option<PlanError> {
        self.applied.unknown_migrations_error()
    }

    /// Refuse changes when released migrations changed; returns warnings for
    /// changed development migrations.
    fn check_checksums(&self) -> Result<Vec<Warning>, Error> {
        let released: Vec<ChangedMigration> = self
            .changed_migrations
            .iter()
            .filter(|changed| changed.release_kind == ReleaseKind::Released)
            .cloned()
            .collect();
        if !released.is_empty() {
            return Err(Error::ChangedReleasedMigrations(released));
        }
        Ok(self.changed_migrations.iter().cloned().map(Warning::ChangedDevelopmentMigration).collect())
    }

    /// The plan down to `target`. Migrations this catalog does not know
    /// block it: from a newer release they are the newest, and either way
    /// this build cannot revert them.
    fn downgrade_plan(&self, catalog: &MigrationCatalog, target: ReleaseName) -> Result<DowngradePlan, Error> {
        if let Some(error) = self.applied.unknown_migrations_error() {
            return Err(error.into());
        }
        Ok(DowngradePlan::compute(catalog, &self.applied_migrations, target)?)
    }

    /// Checks before applying or reverting: nothing half-done, no changed
    /// released migrations.
    fn ready_for_changes(&self) -> Result<Vec<Warning>, Error> {
        if let Some(half_done) = &self.half_done {
            return Err(Error::HalfDone(half_done.clone()));
        }
        self.check_checksums()
    }
}

impl fmt::Display for DatabaseStatus {
    /// The release (with advice when the database ran migrations this build
    /// does not know), the applied migrations, the half-done migration and
    /// changed migrations, one `label: value` line each.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(formatter, "release:   {}", self.release)?;
        if let Some(unknown) = self.unknown_migrations() {
            writeln!(formatter, "advice:    {unknown}")?;
        }
        let applied: Vec<&str> = self.applied_migrations.iter().map(|migration| migration.as_str()).collect();
        write!(formatter, "applied:   {}", applied.join(", "))?;
        match &self.half_done {
            Some(half_done) => write!(
                formatter,
                "\nhalf-done: {half_done}  can resume: {}  can abort: {}  checkpoint: {}",
                half_done.can_resume,
                half_done.can_abort,
                half_done.checkpoint.as_ref().map_or("-".to_owned(), ToString::to_string)
            )?,
            None => write!(formatter, "\nhalf-done: -")?,
        }
        for changed in &self.changed_migrations {
            write!(
                formatter,
                "\nchanged:   {} ({}) was edited after it was applied",
                changed.migration, changed.release
            )?;
        }
        if self.run_in_progress {
            write!(formatter, "\nrunning:   another process holds the run lock (a migration run is in progress)")?;
        }
        for problem in &self.untrusted_state_tables {
            write!(formatter, "\nwarning:   state table {problem}")?;
        }
        for squash in &self.recognised_squashes {
            write!(
                formatter,
                "\nsquashed:  {} stands for {}, which ran here",
                squash.migration,
                squash.replaced.join(", ")
            )?;
        }
        Ok(())
    }
}

/// A problem that did not stop a command.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Warning {
    /// A development migration changed after it was applied (released ones
    /// stop the command instead): recreate the database.
    ChangedDevelopmentMigration(ChangedMigration),
    /// Another session holds the run lock (anyone who can connect can take
    /// it); the database was ready anyway.
    RunLockHeld,
    /// The state tables could not be trusted for changes (see
    /// [`DatabaseStatus::untrusted_state_tables`]).
    UntrustedStateTable(String),
    /// The schema differs from the release's expected schema
    /// ([`SchemaCheck::Warn`]), or a check asked for could not run.
    Schema {
        /// When it was checked.
        moment: SchemaCheckMoment,
        /// The comparison, or why there was none.
        verification: Box<SchemaVerification>,
    },
}

impl fmt::Display for Warning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Warning::ChangedDevelopmentMigration(changed) => write!(
                formatter,
                "development migration {} changed after it was applied; consider recreating this database",
                changed.migration
            ),
            Warning::RunLockHeld => formatter.write_str("another session holds the run lock"),
            Warning::UntrustedStateTable(problem) => write!(formatter, "state table {problem}"),
            Warning::Schema { moment, verification } => write!(formatter, "{moment}: {verification}"),
        }
    }
}

/// Which command produced a [`RunOutcome`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Operation {
    /// [`Runner::upgrade`] or [`Runner::upgrade_to`] (also
    /// [`StartupPolicy::Upgrade`]).
    Upgrade,
    /// [`Runner::downgrade_to`].
    Downgrade,
    /// [`Runner::revert`].
    Revert,
    /// [`Runner::resume`].
    Resume,
    /// [`Runner::abort`].
    Abort,
    /// [`StartupPolicy::Require`]: nothing runs.
    Check,
}

impl Operation {
    /// What its migrations were: `applied`, `reverted`, ...
    pub fn past_tense(self) -> &'static str {
        match self {
            Operation::Upgrade => "applied",
            Operation::Downgrade | Operation::Revert => "reverted",
            Operation::Resume => "resumed",
            Operation::Abort => "aborted",
            Operation::Check => "checked",
        }
    }
}

/// Result of a command that ran migrations.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RunOutcome {
    /// The command.
    pub operation: Operation,
    /// The migrations the command ran, in order.
    pub migrations: Vec<MigrationId>,
    /// Problems that did not stop the command.
    pub warnings: Vec<Warning>,
}

impl RunOutcome {
    fn new(operation: Operation, warnings: Vec<Warning>) -> Self {
        RunOutcome { operation, migrations: Vec::new(), warnings }
    }
}

impl fmt::Display for RunOutcome {
    /// One `warning:` line per warning, then `applied: a, b` (the verb from
    /// the operation), or `nothing to do`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for warning in &self.warnings {
            writeln!(formatter, "warning: {warning}")?;
        }
        if self.migrations.is_empty() {
            formatter.write_str("nothing to do")
        } else {
            let migrations: Vec<&str> = self.migrations.iter().map(|migration| migration.as_str()).collect();
            write!(formatter, "{}: {}", self.operation.past_tense(), migrations.join(", "))
        }
    }
}

/// `application_name` of the runner's own connections. The maintenance
/// check ignores them: a session of an earlier command may still be closing,
/// and concurrent runners are already excluded by the advisory lock.
pub const RUNNER_APPLICATION_NAME: &str = "sqlx-schema";

/// The `WHERE` clause selecting the client sessions on database `$1` that
/// maintenance mode does not allow: every client backend except this connection and idle sessions of
/// the runner itself (`application_name` `$2`, same role, no open
/// transaction): a session of an earlier command may still be closing, and
/// another operator's `status` may be reading. The name alone is not
/// trusted, since any client can set it. Autovacuum and extension
/// background workers are not client backends: they are not the
/// application, cannot be terminated by a non-superuser, and must not block
/// maintenance.
macro_rules! other_sessions {
    () => {
        "WHERE datname = $1 AND pid <> pg_backend_pid() AND backend_type = 'client backend'
           AND NOT (application_name = $2 AND usename = current_user AND state = 'idle')"
    };
}

/// Connections held while a command changes the database.
struct MaintenanceSession {
    /// Holds the run lock for as long as it is open, and runs the
    /// maintenance check (a second connection to the target database).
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
    target_release: ReleaseName,
}

impl fmt::Debug for Runner {
    /// The connection options without their password.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Runner")
            .field("target", &crate::connection::Redacted(&self.target))
            .field("target_release", &self.target_release)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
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
/// runner.upgrade().await?;
/// # Ok(())
/// # }
/// ```
#[must_use]
pub struct RunnerBuilder {
    catalog: Arc<MigrationCatalog>,
    target: PgConnectOptions,
    options: RunnerOptions,
}

impl fmt::Debug for RunnerBuilder {
    /// The connection options without their password.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RunnerBuilder")
            .field("target", &crate::connection::Redacted(&self.target))
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl RunnerBuilder {
    /// Replace every option at once.
    pub fn options(mut self, options: RunnerOptions) -> Self {
        self.options = options;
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

    /// What happens when the schema differs from the release's expected
    /// schema before an upgrade (see [`RunnerOptions::schema_check_before_upgrade`]).
    pub fn schema_check_before_upgrade(mut self, check: SchemaCheck) -> Self {
        self.options.schema_check_before_upgrade = check;
        self
    }

    /// What happens when the schema differs from the target's expected
    /// schema after an upgrade (see [`RunnerOptions::schema_check_after_upgrade`]).
    pub fn schema_check_after_upgrade(mut self, check: SchemaCheck) -> Self {
        self.options.schema_check_after_upgrade = check;
        self
    }

    /// The release this build expects (see [`RunnerOptions::target_release`]).
    pub fn target_release(mut self, release: impl Into<String>) -> Self {
        self.options.target_release = Some(release.into());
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
        let target_release = match &self.options.target_release {
            None => latest_release(&self.catalog),
            Some(name) => {
                self.catalog.find_release(name).ok_or_else(|| Error::Plan(PlanError::UnknownRelease(name.clone())))?
            }
        };
        let target = self.target.application_name(RUNNER_APPLICATION_NAME);
        Ok(Runner { catalog: self.catalog, target, database_name, options: self.options, target_release })
    }
}

/// `bytes` as lowercase hex.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Everything `catalog` contains: development when it has migrations (or
/// before the first release), otherwise the main head.
fn latest_release(catalog: &MigrationCatalog) -> ReleaseName {
    let tree = catalog.tree();
    if tree.release(tree.development()).migrations.is_empty() { tree.main_head() } else { tree.development() }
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

    /// The run lock's key: a session-level advisory lock
    /// (`pg_advisory_lock(key)`) in the target database, derived from the
    /// database name. `pg_locks` shows a holder with `locktype = 'advisory'`,
    /// `classid` = the key's high 32 bits and `objid` = its low 32 bits.
    pub fn lock_key(&self) -> i64 {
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
        // The run lock lives in the target database itself: every runner of
        // this database meets there, and only roles that may connect to it
        // can take the lock.
        let mut administration = PgConnection::connect_with(&self.target).await?;
        check_server_version(&mut administration).await?;
        keep_alive(&mut administration).await?;

        let lock_key = self.lock_key();
        let locked: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_lock($1)").bind(lock_key).fetch_one(&mut administration).await?;
        if !locked {
            let holder = self.lock_holder(&mut administration).await.ok().flatten();
            let _ = administration.close().await;
            return Err(Error::LockHeld { database: self.database_name.clone(), holder });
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
        let sessions: i64 = sqlx::query_scalar(concat!("SELECT count(*) FROM pg_stat_activity ", other_sessions!()))
            .bind(&self.database_name)
            .bind(RUNNER_APPLICATION_NAME)
            .fetch_one(&mut *administration)
            .await?;
        if sessions > 0 {
            if !self.options.disconnect_other_sessions {
                return Err(Error::NotInMaintenanceMode { database: self.database_name.clone(), sessions });
            }
            // The same sessions the check counted.
            sqlx::query(concat!("SELECT pg_terminate_backend(pid) FROM pg_stat_activity ", other_sessions!()))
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
        let status = self.status_on(&mut connection).await;
        let _ = connection.close().await;
        status
    }

    async fn status_on(&self, connection: &mut PgConnection) -> Result<DatabaseStatus, Error> {
        check_server_version(connection).await?;
        let run_in_progress = self.run_lock_held(connection).await?;
        let untrusted_state_tables = StateTables::trust_problems(connection).await?.into_vec();
        if !StateTables::exist(connection).await? {
            return Ok(DatabaseStatus {
                release: ReleaseMatch::Empty,
                applied_migrations: Vec::new(),
                applied: AppliedMigrationSet::default(),
                half_done: None,
                changed_migrations: Vec::new(),
                run_in_progress,
                untrusted_state_tables,
                recognised_squashes: Vec::new(),
            });
        }
        Ok(DatabaseStatus { run_in_progress, untrusted_state_tables, ..self.read_status(connection).await? })
    }

    /// Whether some session holds the run lock (in [`pg_locks`]).
    ///
    /// [`pg_locks`]: https://www.postgresql.org/docs/current/view-pg-locks.html
    async fn run_lock_held(&self, connection: &mut PgConnection) -> Result<bool, Error> {
        let (high, low) = self.lock_key_halves();
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks lock JOIN pg_database database ON database.oid = lock.database
                            WHERE lock.locktype = 'advisory' AND lock.objsubid = 1 AND lock.granted
                              AND database.datname = $1 AND lock.classid::bigint = $2 AND lock.objid::bigint = $3)",
        )
        .bind(&self.database_name)
        .bind(high)
        .bind(low)
        .fetch_one(&mut *connection)
        .await?)
    }

    /// The run lock's key as `pg_locks` stores a bigint advisory lock:
    /// `classid` (high half) and `objid` (low half), both unsigned.
    fn lock_key_halves(&self) -> (i64, i64) {
        let key = self.lock_key();
        ((key >> 32) & 0xffff_ffff, key & 0xffff_ffff)
    }

    /// The session holding the run lock.
    async fn lock_holder(&self, administration: &mut PgConnection) -> Result<Option<LockHolder>, sqlx::Error> {
        let (high, low) = self.lock_key_halves();
        /// Process id, role, application name, client address.
        type HolderRow = (i32, Option<String>, Option<String>, Option<String>);
        let row: Option<HolderRow> = sqlx::query_as(
            "SELECT activity.pid, activity.usename::text, activity.application_name, host(activity.client_addr)
             FROM pg_locks lock JOIN pg_stat_activity activity ON activity.pid = lock.pid
             WHERE lock.locktype = 'advisory' AND lock.objsubid = 1 AND lock.granted
               AND lock.database = (SELECT oid FROM pg_database WHERE datname = current_database())
               AND lock.classid::bigint = $1 AND lock.objid::bigint = $2",
        )
        .bind(high)
        .bind(low)
        .fetch_optional(&mut *administration)
        .await?;
        Ok(row.map(|(process_id, user, application_name, client_address)| LockHolder {
            process_id,
            user: user.unwrap_or_default(),
            application_name: application_name.unwrap_or_default(),
            client_address,
        }))
    }

    async fn read_status(&self, connection: &mut PgConnection) -> Result<DatabaseStatus, Error> {
        let records = StateTables::load_all(connection).await?;
        let completion_order = StateTables::completion_order(connection).await?;

        let applied_records: Vec<&MigrationStateRecord> = records.iter().filter(|record| record.is_applied()).collect();
        // Migrations this build does not know may be ones a squash replaced.
        let unknown: std::collections::BTreeMap<String, String> = applied_records
            .iter()
            .filter(|record| self.catalog.find_migration(&record.migration_id).is_none())
            .map(|record| (record.migration_id.clone(), hex(&record.checksum)))
            .collect();
        let recognition = self.catalog.recognise(&unknown);
        let replaced: std::collections::HashSet<&str> =
            recognition.squashes.iter().flat_map(|(_, replaced)| replaced.iter().map(String::as_str)).collect();
        let mut applied = AppliedMigrationSet::from_database_ids(
            &self.catalog,
            applied_records
                .iter()
                .map(|record| record.migration_id.as_str())
                .filter(|id| !replaced.contains(id))
                .chain(recognition.squashes.iter().map(|(migration, _)| migration.as_str())),
        );
        applied.set_replaced_with_others(recognition.replaced_with_others);
        let recognised_squashes: Vec<RecognisedSquash> = recognition
            .squashes
            .into_iter()
            .map(|(migration, replaced)| RecognisedSquash { migration, replaced })
            .collect();

        // A squashed migration (recognised now, or recorded so earlier) counts
        // as completed where the last migration it replaced did, so reverts
        // and downgrades keep the order the database ran things in.
        let mut stands_for: std::collections::HashMap<String, MigrationId> = std::collections::HashMap::new();
        for squash in &recognised_squashes {
            for replaced in &squash.replaced {
                stands_for.insert(replaced.clone(), squash.migration);
            }
        }
        for (migration, replaced) in StateTables::recognised_squashes(connection).await? {
            if let Some(migration) = self.catalog.find_migration(&migration) {
                for id in replaced {
                    stands_for.insert(id, migration.id);
                }
            }
        }
        // Each applied migration at its last completion: later completions of
        // what a squash replaced move it later.
        let mut last_completion: std::collections::HashMap<MigrationId, usize> = std::collections::HashMap::new();
        for (position, id) in completion_order.iter().enumerate() {
            let migration = match self.catalog.find_migration(id) {
                Some(migration) => migration.id,
                None => match stands_for.get(id) {
                    Some(squashed) => *squashed,
                    None => continue,
                },
            };
            if applied.contains(migration) {
                last_completion.insert(migration, position);
            }
        }
        let mut applied_migrations: Vec<MigrationId> = last_completion.keys().copied().collect();
        applied_migrations.sort_by_key(|migration| last_completion.get(migration).copied());
        for migration in applied.known_migrations() {
            if !last_completion.contains_key(&migration) {
                applied_migrations.push(migration);
            }
        }

        let mut half_done = self.find_half_done(&records)?;
        if let Some(half) = &mut half_done
            && half.can_abort
            && half.phase != Phase::Aborting
            && self.executor(half.migration).started_post_statement(connection, half.direction).await?
        {
            half.can_abort = false;
        }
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
            run_in_progress: false,
            untrusted_state_tables: Vec::new(),
            recognised_squashes,
        })
    }

    /// Record each recognised squash in the state tables: the squashed
    /// migration as applied (stamped) in place of the ones it replaced, in one
    /// transaction.
    async fn record_recognised_squashes(
        &self,
        connection: &mut PgConnection,
        status: &DatabaseStatus,
    ) -> Result<(), Error> {
        if status.recognised_squashes.is_empty() {
            return Ok(());
        }
        let mut transaction = connection.begin().await?;
        for squash in &status.recognised_squashes {
            for replaced in &squash.replaced {
                sqlx::query("DELETE FROM public.migration_state WHERE migration_id = $1")
                    .bind(replaced)
                    .execute(&mut *transaction)
                    .await?;
            }
            let migration = self.catalog.migration(squash.migration);
            let state = DirectionState::of(migration, Direction::Up);
            state.start(&mut transaction, Phase::PostDone).await?;
            state.log(&mut transaction, MigrationEvent::Recognised, Some(&squash.replaced.join(","))).await?;
        }
        transaction.commit().await?;
        Ok(())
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
            can_resume: record.phase.can_resume(mode, migration.has_code()),
            can_abort: record.phase == Phase::Aborting || record.phase.can_abort(mode),
        }))
    }

    /// The release a command without a release name works towards
    /// (see [`RunnerOptions::target_release`]; by default everything the
    /// build contains: development when it has migrations, else the main head).
    pub fn target_release(&self) -> ReleaseName {
        self.target_release
    }

    /// The release called `name` in this runner's catalog.
    fn release_named(&self, name: &str) -> Result<ReleaseName, Error> {
        self.catalog.find_release(name).ok_or_else(|| Error::Plan(PlanError::UnknownRelease(name.to_owned())))
    }

    /// Make sure the database is at [`Runner::target_release`] before the
    /// application uses it; call it at startup, before opening the
    /// application's connection pool:
    ///
    /// ```no_run
    /// # use sqlx_schema::{Error, Runner, StartupPolicy};
    /// # async fn example(runner: Runner) -> Result<(), Error> {
    /// let outcome = runner.ensure_ready(StartupPolicy::Require).await?;
    /// for warning in &outcome.warnings {
    ///     eprintln!("warning: {warning}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Both policies fail when the database cannot be used by this build: a
    /// half-done migration ([`Error::HalfDone`]), changed released
    /// migrations ([`Error::ChangedReleasedMigrations`]), migrations this
    /// build does not know because a newer release ran
    /// ([`PlanError::MigrationsNotInCatalog`]) or because the database is
    /// behind a squash or retirement ([`PlanError::ReplacedWithUnrunMigrations`]),
    /// or a database on another
    /// release line ([`PlanError::MigrationsNotOnTargetLine`]). With
    /// [`StartupPolicy::Require`] pending migrations fail with
    /// [`Error::NotReady`]; with [`StartupPolicy::Upgrade`] they run, and
    /// the outcome lists them.
    pub async fn ensure_ready(&self, policy: StartupPolicy) -> Result<RunOutcome, Error> {
        match policy {
            StartupPolicy::Upgrade => self.upgrade().await,
            StartupPolicy::Require => {
                let status = self.status().await?;
                let readiness = status.ready_for_changes().and_then(|warnings| {
                    Ok((warnings, UpgradePlan::compute(&self.catalog, &status.applied, self.target_release)?))
                });
                let state_table_warnings =
                    status.untrusted_state_tables.iter().cloned().map(Warning::UntrustedStateTable);
                match readiness {
                    // Ready: someone holding the run lock (anyone who can
                    // connect to the database can take it) does not stop
                    // the application.
                    Ok((mut warnings, plan)) if plan.is_empty() => {
                        if status.run_in_progress {
                            warnings.push(Warning::RunLockHeld);
                        }
                        warnings.extend(state_table_warnings);
                        let policy = self.options.schema_check_before_upgrade;
                        if policy != SchemaCheck::NotChecked {
                            let mut connection = PgConnection::connect_with(&self.target).await?;
                            let verification =
                                crate::schema_check::verify_schema_on(&self.catalog, &mut connection, &status.release)
                                    .await;
                            let _ = connection.close().await;
                            warnings.extend(self.apply_schema_check(
                                policy,
                                SchemaCheckMoment::Now,
                                verification?,
                                &[],
                            )?);
                        }
                        Ok(RunOutcome::new(Operation::Check, warnings))
                    }
                    // Changed released migrations: no run can make the
                    // database ready, so the lock does not matter.
                    Err(error @ Error::ChangedReleasedMigrations(_)) => Err(error),
                    // Not ready, and a run is going on: it may be the one
                    // getting the database ready (a half-done migration).
                    _ if status.run_in_progress => Err(Error::RunInProgress { database: self.database_name.clone() }),
                    Ok((mut warnings, plan)) => {
                        warnings.extend(state_table_warnings);
                        Err(Error::NotReady { target: plan.target, pending: plan.migrations_to_apply, warnings })
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// The plan to [`Runner::target_release`], without running it.
    pub async fn plan(&self) -> Result<UpgradePlan, Error> {
        self.plan_upgrade(self.target_release).await
    }

    /// The plan to the release named `release`, without running it.
    pub async fn plan_to(&self, release: impl AsRef<str>) -> Result<UpgradePlan, Error> {
        self.plan_upgrade(self.release_named(release.as_ref())?).await
    }

    /// The way to the release named `release` from where the database is:
    /// the upgrade plan, or, when the database is past the release
    /// ([`PlanError::DatabaseAhead`]), the downgrade plan (or why a downgrade
    /// is refused).
    pub async fn plan_change_to(&self, release: impl AsRef<str>) -> Result<MigrationPlan, Error> {
        let target = self.release_named(release.as_ref())?;
        let status = self.status().await?;
        match UpgradePlan::compute(&self.catalog, &status.applied, target) {
            Ok(plan) => Ok(MigrationPlan::Upgrade(plan)),
            Err(PlanError::DatabaseAhead { .. }) => {
                Ok(MigrationPlan::Downgrade(status.downgrade_plan(&self.catalog, target)?))
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn plan_upgrade(&self, target: ReleaseName) -> Result<UpgradePlan, Error> {
        let status = self.status().await?;
        Ok(UpgradePlan::compute(&self.catalog, &status.applied, target)?)
    }

    fn executor(&self, migration: MigrationId) -> MigrationExecutor {
        MigrationExecutor::new(*self.catalog.migration(migration), self.options.fault_injector.clone())
    }

    /// Run `work` with the run lock held and no other client connected,
    /// then release the lock, whatever `work` returned.
    async fn in_maintenance_session<T>(
        &self,
        work: impl AsyncFnOnce(&mut MaintenanceSession) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut session = self.open_maintenance_session().await?;
        let result = work(&mut session).await;
        session.close().await;
        result
    }

    /// Run `migrations` up (an upgrade) or down (a downgrade or revert), in
    /// order, recording them in `outcome`; on a failure the error names the
    /// ones that finished before it.
    async fn run_all(
        &self,
        session: &mut MaintenanceSession,
        migrations: impl IntoIterator<Item = MigrationId>,
        mut outcome: RunOutcome,
    ) -> Result<RunOutcome, Error> {
        let direction = if outcome.operation == Operation::Upgrade { Direction::Up } else { Direction::Down };
        for migration in migrations {
            self.executor(migration)
                .run(&mut session.target, direction)
                .await
                .map_err(|error| error.after_completing(&outcome.migrations))?;
            outcome.migrations.push(migration);
        }
        Ok(outcome)
    }

    /// Bring the database to [`Runner::target_release`].
    pub async fn upgrade(&self) -> Result<RunOutcome, Error> {
        self.upgrade_to_release(self.target_release).await
    }

    /// Bring the database to the release named `release`.
    pub async fn upgrade_to(&self, release: impl AsRef<str>) -> Result<RunOutcome, Error> {
        self.upgrade_to_release(self.release_named(release.as_ref())?).await
    }

    async fn upgrade_to_release(&self, target: ReleaseName) -> Result<RunOutcome, Error> {
        self.in_maintenance_session(async |session| {
            let status = self.read_status(&mut session.target).await?;
            let mut warnings = status.ready_for_changes()?;
            let plan = UpgradePlan::compute(&self.catalog, &status.applied, target)?;
            if self.options.schema_check_before_upgrade != SchemaCheck::NotChecked {
                let verification =
                    crate::schema_check::verify_schema_on(&self.catalog, &mut session.target, &status.release).await?;
                warnings.extend(self.apply_schema_check(
                    self.options.schema_check_before_upgrade,
                    SchemaCheckMoment::BeforeUpgrade,
                    verification,
                    &[],
                )?);
            }
            self.record_recognised_squashes(&mut session.target, &status).await?;
            let mut outcome =
                self.run_all(session, plan.migrations_to_apply, RunOutcome::new(Operation::Upgrade, warnings)).await?;
            if self.options.schema_check_after_upgrade != SchemaCheck::NotChecked {
                let verification =
                    crate::schema_check::verify_against_release(&self.catalog, &mut session.target, target).await?;
                let warnings = self.apply_schema_check(
                    self.options.schema_check_after_upgrade,
                    SchemaCheckMoment::AfterUpgrade,
                    verification,
                    &outcome.migrations,
                )?;
                outcome.warnings.extend(warnings);
            }
            Ok(outcome)
        })
        .await
    }

    /// What `policy` makes of `verification`: an error, warnings or nothing.
    fn apply_schema_check(
        &self,
        policy: SchemaCheck,
        moment: SchemaCheckMoment,
        verification: SchemaVerification,
        applied: &[MigrationId],
    ) -> Result<Vec<Warning>, Error> {
        let differs = verification.has_differences();
        let ran = verification.not_checked.is_none();
        match policy {
            SchemaCheck::NotChecked => Ok(Vec::new()),
            SchemaCheck::Refuse if differs => {
                Err(Error::SchemaDrift { moment, verification: Box::new(verification), applied: applied.to_vec() })
            }
            _ if differs || !ran || verification.version_note.is_some() => {
                Ok(vec![Warning::Schema { moment, verification: Box::new(verification) }])
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Compare the database's schema with the expected schema of the
    /// release it is at (written when the release was cut, embedded in the
    /// build), without changing anything. Says why nothing was compared
    /// when the database is not exactly at a release, or the release has no
    /// expected schema.
    ///
    /// ```no_run
    /// # use sqlx_schema::{Error, Runner};
    /// # async fn example(runner: Runner) -> Result<(), Error> {
    /// let verification = runner.verify_schema().await?;
    /// if verification.has_differences() {
    ///     eprintln!("{verification}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn verify_schema(&self) -> Result<SchemaVerification, Error> {
        let status = self.status().await?;
        if let Some(half_done) = &status.half_done {
            return Ok(SchemaVerification::not_checked(None, format!("{half_done} is half-done")));
        }
        let mut connection = PgConnection::connect_with(&self.target).await?;
        let result = crate::schema_check::verify_schema_on(&self.catalog, &mut connection, &status.release).await;
        let _ = connection.close().await;
        result
    }

    /// The plan to revert the database down to the release named `release`,
    /// without running it.
    pub async fn plan_downgrade_to(&self, release: impl AsRef<str>) -> Result<DowngradePlan, Error> {
        let target = self.release_named(release.as_ref())?;
        let status = self.status().await?;
        status.downgrade_plan(&self.catalog, target)
    }

    /// Revert, newest first, every applied migration that is not part of the
    /// release named `release`, bringing the database down to it. Refuses
    /// before changing anything when that is not possible (see
    /// [`DowngradePlan::compute`]).
    pub async fn downgrade_to(&self, release: impl AsRef<str>) -> Result<RunOutcome, Error> {
        let target = self.release_named(release.as_ref())?;
        self.in_maintenance_session(async |session| {
            let status = self.read_status(&mut session.target).await?;
            let warnings = status.ready_for_changes()?;
            let plan = status.downgrade_plan(&self.catalog, target)?;
            self.record_recognised_squashes(&mut session.target, &status).await?;
            self.run_all(session, plan.migrations_to_revert, RunOutcome::new(Operation::Downgrade, warnings)).await
        })
        .await
    }

    /// Revert the last `count` applied migrations, newest first.
    pub async fn revert(&self, count: usize) -> Result<RunOutcome, Error> {
        self.in_maintenance_session(async |session| {
            let status = self.read_status(&mut session.target).await?;
            let warnings = status.ready_for_changes()?;
            // Migrations this binary does not know (from a newer release, or ones
            // it squashed or retired) cannot be reverted by it, so reverting its
            // own would skip them.
            if let Some(error) = status.applied.unknown_migrations_error() {
                return Err(error.into());
            }
            self.record_recognised_squashes(&mut session.target, &status).await?;
            let newest = status.applied_migrations.iter().rev().take(count).copied();
            self.run_all(session, newest, RunOutcome::new(Operation::Revert, warnings)).await
        })
        .await
    }

    /// Finish the half-done migration from its last committed phase (the code
    /// continues from its checkpoint). Does not apply further migrations.
    pub async fn resume(&self) -> Result<RunOutcome, Error> {
        self.in_maintenance_session(async |session| {
            let status = self.read_status(&mut session.target).await?;
            let warnings = status.check_checksums()?;
            let half_done = status.half_done.ok_or(Error::NoHalfDoneMigration)?;
            if !half_done.can_resume {
                return Err(Error::NotResumable(half_done));
            }
            self.executor(half_done.migration).run(&mut session.target, half_done.direction).await?;
            Ok(RunOutcome { migrations: vec![half_done.migration], ..RunOutcome::new(Operation::Resume, warnings) })
        })
        .await
    }

    /// Undo the half-done migration, returning to the state before it started.
    pub async fn abort(&self) -> Result<RunOutcome, Error> {
        self.in_maintenance_session(async |session| {
            let status = self.read_status(&mut session.target).await?;
            // The abort runs this build's abort file and code, so like resume it
            // refuses when released migrations changed since they ran.
            let warnings = status.check_checksums()?;
            let half_done = status.half_done.ok_or(Error::NoHalfDoneMigration)?;
            if !half_done.can_abort {
                return Err(Error::NotAbortable(half_done));
            }
            self.executor(half_done.migration).abort(&mut session.target, half_done.direction).await?;
            Ok(RunOutcome { migrations: vec![half_done.migration], ..RunOutcome::new(Operation::Abort, warnings) })
        })
        .await
    }

    /// Record the database as being at `release` after checking, with the
    /// run lock held and nobody else connected, that its schema is
    /// `expected` (a fresh build of the release).
    pub(crate) async fn write_stamp(
        &self,
        release: ReleaseName,
        expected: &DatabaseSchema,
    ) -> Result<SchemaComparison, Error> {
        self.in_maintenance_session(async |session| self.write_stamp_in_session(session, release, expected).await).await
    }

    async fn write_stamp_in_session(
        &self,
        session: &mut MaintenanceSession,
        release: ReleaseName,
        expected: &DatabaseSchema,
    ) -> Result<SchemaComparison, Error> {
        let status = self.read_status(&mut session.target).await?;
        if let Some(half_done) = status.half_done {
            return Err(Error::HalfDone(half_done));
        }
        let comparison = expected.compare(&DatabaseSchema::capture(&mut session.target).await?);
        if !comparison.is_identical() {
            return Err(Error::SchemaDiffers { release, comparison: Box::new(comparison) });
        }
        let lineage = self.catalog.tree().lineage(release);
        let applied = lineage.iter().map(|migration| self.catalog.migration(*migration));
        let mut transaction = session.target.begin().await?;
        StateTables::replace_with_applied(&mut transaction, applied).await?;
        transaction.commit().await?;
        Ok(comparison)
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::*;

    #[test]
    fn an_outcome_says_what_its_operation_did() {
        let mut outcome = RunOutcome::new(Operation::Downgrade, vec![Warning::RunLockHeld]);
        assert_eq!(outcome.to_string(), "warning: another session holds the run lock\nnothing to do");
        outcome.migrations = vec![MigrationId::new("b"), MigrationId::new("a")];
        assert_eq!(outcome.to_string(), "warning: another session holds the run lock\nreverted: b, a");
        let resumed =
            RunOutcome { migrations: vec![MigrationId::new("a")], ..RunOutcome::new(Operation::Resume, vec![]) };
        assert_eq!(resumed.to_string(), "resumed: a");
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use sqlx::Connection;
    use sqlx::postgres::{PgConnectOptions, PgConnection, PgSslMode};
    #[cfg(feature = "tls")]
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Without a TLS backend `sslmode=prefer` (the default) silently falls
    /// back to plain text and `sslmode=require` cannot work. A stand-in
    /// server that declines TLS shows which build this is: one with TLS
    /// asks for it and hears "no".
    /// Without the `tls` feature (it is not a default) `sslmode=require`
    /// fails before anything is sent: the build cannot encrypt.
    #[cfg(not(feature = "tls"))]
    #[tokio::test]
    async fn without_the_tls_feature_connections_cannot_require_tls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let options = PgConnectOptions::from_str(&format!("postgres://nobody@127.0.0.1:{port}/nothing"))
            .unwrap()
            .ssl_mode(PgSslMode::Require);
        let error = PgConnection::connect_with(&options).await.unwrap_err().to_string();
        assert!(error.contains("SQLx was built without TLS support"), "{error}");
    }

    #[cfg(feature = "tls")]
    #[tokio::test]
    async fn the_tls_feature_lets_connections_require_tls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut ssl_request = [0_u8; 8];
            socket.read_exact(&mut ssl_request).await.unwrap();
            socket.write_all(b"N").await.unwrap();
        });
        let options = PgConnectOptions::from_str(&format!("postgres://nobody@127.0.0.1:{port}/nothing"))
            .unwrap()
            .ssl_mode(PgSslMode::Require);
        let error = PgConnection::connect_with(&options).await.unwrap_err().to_string();
        assert!(error.contains("server does not support TLS"), "{error}");
        server.abort();
    }
}
