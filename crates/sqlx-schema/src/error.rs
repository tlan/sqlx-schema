//! Errors returned by the runner, the verifier and the command line.

use crate::catalog::CatalogError;
use crate::migration::{Direction, MigrationId};
use crate::migration_code::MigrationCodeError;
use crate::plan::PlanError;
use crate::runner::HalfDoneMigration;

/// Everything the runner, the verifier and the command line can fail with.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A database error outside a migration's own work (connecting, the
    /// state tables, the maintenance check).
    #[error(transparent)]
    Database(#[from] sqlx::Error),

    /// A migration's SQL file or Rust code failed. The transaction of the
    /// failing phase was rolled back; in phased mode the phases committed
    /// before it remain, and the migration is half-done.
    #[error("migration {migration} {direction} failed: {source}")]
    MigrationFailed {
        /// The failing migration.
        migration: MigrationId,
        /// The direction that was running.
        direction: Direction,
        /// The SQL error ([`SqlFileError`](crate::SqlFileError)), the code's
        /// error, or a [`SimulatedCrash`](crate::SimulatedCrash).
        #[source]
        source: MigrationCodeError,
    },

    /// The catalog definition is invalid.
    #[error(transparent)]
    Catalog(#[from] CatalogError),

    /// No upgrade plan exists from the database's state to the target.
    #[error(transparent)]
    Plan(#[from] PlanError),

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
    #[error("another migration run holds the lock for database `{0}`")]
    LockHeld(String),

    /// The SQL of migrations in a released release changed after they were
    /// applied (their checksums differ). Changed development migrations only
    /// warn.
    #[error("released migrations changed after they were applied: {}", .0.join(", "))]
    ChangedReleasedMigrations(Vec<String>),

    /// The state tables contradict themselves or the catalog, e.g. two
    /// half-done migrations.
    #[error("the migration state is inconsistent: {0}")]
    InconsistentState(String),

    /// The verifier could not set up its scratch server or databases.
    #[error("verification setup failed: {0}")]
    Verification(String),

    /// Reading or writing files, e.g. a squash draft.
    #[error(transparent)]
    Io(#[from] std::io::Error),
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
        Error::MigrationFailed { migration, direction, source: source.into() }
    }
}
