//! Errors returned by the runner, the verifier and the command line.

use crate::catalog::CatalogError;
use crate::migration::{Direction, MigrationId};
use crate::migration_code::MigrationCodeError;
use crate::plan::PlanError;
use crate::release::ReleaseName;
use crate::runner::{ChangedMigration, HalfDoneMigration};

/// Everything the runner, the verifier and the command line can fail with.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A database error outside a migration's own work (connecting, the
    /// state tables, the maintenance check).
    #[error(transparent)]
    Database(#[from] sqlx::Error),

    /// A migration's SQL file or Rust code failed. The transaction of the
    /// failing phase was rolled back; in phased mode the phases committed
    /// before it remain, and the migration is half-done.
    #[error("migration {migration} {direction} failed: {source}{}", finished_before(.completed))]
    MigrationFailed {
        /// The failing migration.
        migration: MigrationId,
        /// The direction that was running.
        direction: Direction,
        /// The SQL error ([`SqlFileError`](crate::SqlFileError)), the code's
        /// error, or a [`SimulatedCrash`](crate::SimulatedCrash).
        #[source]
        source: MigrationCodeError,
        /// The migrations the same command finished before this one failed
        /// (applied by an upgrade, reverted by a downgrade or revert); they
        /// stay done. (Other errors, e.g. a lost connection, do not carry
        /// this; `Runner::status` shows where the database is.)
        completed: Vec<MigrationId>,
    },

    /// The catalog definition is invalid.
    #[error(transparent)]
    Catalog(#[from] CatalogError),

    /// No upgrade plan exists from the database's state to the target.
    #[error(transparent)]
    Plan(#[from] PlanError),

    /// [`Runner::ensure_ready`](crate::Runner::ensure_ready) with
    /// [`StartupPolicy::Require`](crate::StartupPolicy::Require): the
    /// database is not at the release this build expects yet.
    #[error(
        "the database is not at release {target}: {} migration(s) pending ({}); run upgrade first",
        .pending.len(),
        pending.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
    )]
    NotReady {
        /// The release this build expects.
        target: ReleaseName,
        /// The migrations an upgrade would run, in order.
        pending: Vec<MigrationId>,
        /// Problems that would not stop the upgrade, e.g. changed
        /// development migrations.
        warnings: Vec<crate::runner::Warning>,
    },

    /// [`Runner::ensure_ready`](crate::Runner::ensure_ready) with
    /// [`StartupPolicy::Require`](crate::StartupPolicy::Require): another
    /// process holds the run lock, so migrations are being run right now.
    #[error("a migration run is in progress on database `{database}`; wait for it to finish")]
    RunInProgress {
        /// The target database.
        database: String,
    },

    /// `resume` or `abort` with no half-done migration.
    #[error("no migration is half-done; there is nothing to resume or abort")]
    NoHalfDoneMigration,

    /// The half-done migration cannot be resumed: an abort has started, or
    /// it is not configured as resumable. Abort it instead.
    #[error("{} cannot be resumed because {}; run abort", .0, resume_obstacle(.0))]
    NotResumable(HalfDoneMigration),

    /// The half-done migration is not configured as abortable; resume it instead.
    #[error("{0} is not configured as abortable; run resume")]
    NotAbortable(HalfDoneMigration),

    /// A revert or downgrade reached a migration without down files.
    #[error("migration {0} has no down files and cannot be reverted")]
    NotReversible(MigrationId),

    /// `stamp`: the database's schema is not the schema of a fresh build of
    /// the release, so it is not stamped.
    #[error("the database schema differs from a fresh {release}, not stamping: {}", comparison.summary(10))]
    SchemaDiffers {
        /// The release the database was to be stamped as.
        release: ReleaseName,
        /// How the schemas differ.
        comparison: Box<crate::schema::SchemaComparison>,
    },

    /// The database's schema differs from its release's expected schema and
    /// [`SchemaCheck::Refuse`](crate::SchemaCheck::Refuse) was chosen. Before
    /// an upgrade nothing ran; after one, `applied` ran and committed.
    #[error("{}", schema_drift_message(*moment, verification, applied))]
    SchemaDrift {
        /// When it was checked.
        moment: crate::SchemaCheckMoment,
        /// The comparison.
        verification: Box<crate::SchemaVerification>,
        /// Migrations the upgrade applied before the check (after an upgrade).
        applied: Vec<MigrationId>,
    },

    /// A half-done migration blocks the command; resume or abort it first.
    #[error("{0} is half-done; run resume or abort first")]
    HalfDone(HalfDoneMigration),

    /// The command is not possible in the current state, e.g. nothing to
    /// resume, an abort of a migration that is not abortable, or missing
    /// command-line options. The message says why.
    #[error("{0}")]
    NotAllowed(String),

    /// The server is older than
    /// [`MINIMUM_SERVER_MAJOR_VERSION`](crate::MINIMUM_SERVER_MAJOR_VERSION).
    #[error("PostgreSQL {version} is not supported; sqlx-schema needs PostgreSQL {minimum_major_version} or newer")]
    UnsupportedServer {
        /// The server's `server_version`, e.g. `12.20`.
        version: String,
        /// The oldest supported major version.
        minimum_major_version: i32,
    },

    /// Other client sessions are connected to the target database, and
    /// `disconnect_other_sessions` is off.
    #[error("database `{database}` has {sessions} other session(s); stop the application or allow disconnecting them")]
    NotInMaintenanceMode {
        /// The target database.
        database: String,
        /// How many other client sessions are connected.
        sessions: i64,
    },

    /// Another run holds the advisory lock for this database.
    #[error("another migration run holds the lock for database `{database}`{}", holder.as_ref().map(|holder| format!(" ({holder})")).unwrap_or_default())]
    LockHeld {
        /// The target database.
        database: String,
        /// The session holding the lock, when it could be seen (it may have
        /// ended in between, or the role may not see other sessions).
        holder: Option<LockHolder>,
    },

    /// The SQL of migrations in a released release changed after they were
    /// applied (their checksums differ). Changed development migrations only
    /// warn.
    #[error("released migrations changed after they were applied: {}", join_changed(.0))]
    ChangedReleasedMigrations(Vec<ChangedMigration>),

    /// The state tables cannot be trusted: another role owns them, they have
    /// triggers, rules or row security, or they are outside `public` (see
    /// [`StateTables::check_trusted`](crate::StateTables::check_trusted)).
    #[error("the migration state tables cannot be trusted: {}; inspect them and drop or fix them by hand", .0.join("; "))]
    UntrustedStateTables(sqlx_schema_layout::Problems),

    /// The state tables contradict themselves or the catalog, e.g. two
    /// half-done migrations.
    #[error("the migration state is inconsistent: {0}")]
    InconsistentState(String),

    /// The verifier could not set up its scratch server or databases.
    #[error("verification setup failed: {0}")]
    Verification(String),

    /// Reading or writing a file or directory failed.
    #[error("{}: {source}", path.display())]
    File {
        /// The file or directory involved.
        path: std::path::PathBuf,
        /// What went wrong.
        #[source]
        source: std::io::Error,
    },

    /// The migration set on disk differs from what this build embeds (its
    /// settings file or migration files): rebuild before editing it.
    #[error("the migrations in {} differ from this build ({}); rebuild and run again", directory.display(), differences.join("; "))]
    SourceDiffers {
        /// The migration set's crate directory.
        directory: std::path::PathBuf,
        /// What differs.
        differences: sqlx_schema_layout::Problems,
    },

    /// Changing the migrations directory failed halfway; what was done is
    /// undone, except what `not_undone` lists (to fix by hand).
    #[error(
        "{description} failed ({source}); {}",
        if not_undone.is_empty() {
            "nothing was changed".to_owned()
        } else {
            format!("it could not be undone completely; fix by hand: {}", not_undone.join("; "))
        }
    )]
    ChangesFailed {
        /// The command, e.g. `accepting the squash proposal for R4`.
        description: String,
        /// What failed.
        #[source]
        source: Box<Error>,
        /// Changes that could not be undone.
        not_undone: sqlx_schema_layout::Problems,
    },
}

impl Error {
    /// [`Error::NotAllowed`]: the command is not possible in the current
    /// state, for the reason `message` gives.
    pub(crate) fn refused(message: impl Into<String>) -> Self {
        Error::NotAllowed(message.into())
    }

    pub(crate) fn migration_failed(
        migration: MigrationId,
        direction: Direction,
        source: impl Into<MigrationCodeError>,
    ) -> Self {
        Error::MigrationFailed { migration, direction, source: source.into(), completed: Vec::new() }
    }

    /// Record in a [`Error::MigrationFailed`] what the command finished
    /// before it; other errors are returned unchanged.
    pub(crate) fn after_completing(self, finished: &[MigrationId]) -> Self {
        match self {
            Error::MigrationFailed { migration, direction, source, .. } => {
                Error::MigrationFailed { migration, direction, source, completed: finished.to_vec() }
            }
            other => other,
        }
    }
}

/// `; finished before it: a, b` for a failure after other migrations, or nothing.
fn finished_before(completed: &[MigrationId]) -> String {
    if completed.is_empty() {
        String::new()
    } else {
        let ids: Vec<&str> = completed.iter().map(|migration| migration.as_str()).collect();
        format!(" (this command finished {} before it)", ids.join(", "))
    }
}

fn resume_obstacle(half_done: &HalfDoneMigration) -> &'static str {
    if half_done.phase == crate::Phase::Aborting { "an abort has started" } else { "it is not configured as resumable" }
}

fn join_changed(changed: &[ChangedMigration]) -> String {
    changed.iter().map(|changed| format!("{} ({})", changed.migration, changed.release)).collect::<Vec<_>>().join(", ")
}

/// The session holding the run lock, as `pg_stat_activity` shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LockHolder {
    /// Its server process id (`pg_terminate_backend` takes it).
    pub process_id: i32,
    /// Its role.
    pub user: String,
    /// Its `application_name`.
    pub application_name: String,
    /// The client's address; `None` for a Unix-domain socket.
    pub client_address: Option<String>,
}

impl std::fmt::Display for LockHolder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "held by process {}, role {}", self.process_id, printable(&self.user))?;
        if !self.application_name.is_empty() {
            write!(formatter, ", application {}", printable(&self.application_name))?;
        }
        if let Some(address) = &self.client_address {
            write!(formatter, ", from {address}")?;
        }
        Ok(())
    }
}

/// Name the file in an I/O error: `fs::write(&path, text).at(&path)?`.
pub(crate) trait FileContext<Value> {
    /// The error as [`Error::File`] naming `path`.
    fn at(self, path: &std::path::Path) -> Result<Value, Error>;
}

impl<Value> FileContext<Value> for std::io::Result<Value> {
    fn at(self, path: &std::path::Path) -> Result<Value, Error> {
        self.map_err(|source| Error::File { path: path.to_owned(), source })
    }
}

/// `text` safe for a terminal: control characters (terminal escape
/// sequences among them) are written as escapes, everything else, non-ASCII
/// names included, as it is. For text that comes from a database, where any
/// role able to create objects chooses the names.
pub(crate) fn printable(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() && character != '\n' {
                character.escape_default().to_string()
            } else {
                character.to_string()
            }
        })
        .collect()
}

fn schema_drift_message(
    moment: crate::SchemaCheckMoment,
    verification: &crate::SchemaVerification,
    applied: &[MigrationId],
) -> String {
    let done = if applied.is_empty() {
        "nothing was changed".to_owned()
    } else {
        let applied: Vec<&str> = applied.iter().map(|migration| migration.as_str()).collect();
        format!("the upgrade applied {} first", applied.join(", "))
    };
    format!("{moment}, {verification}; {done}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printable_escapes_control_characters_only() {
        assert_eq!(printable("t\u{1b}]52;c;x\u{7}ä\nb"), "t\\u{1b}]52;c;x\\u{7}ä\nb");
    }
}
