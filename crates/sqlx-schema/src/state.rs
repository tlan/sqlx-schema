//! The two bookkeeping tables in the migrated database.
//!
//! `migration_state` has one row per migration that ever started: direction,
//! last committed phase, checksum and checkpoint. Every change to it happens
//! in the same transaction as the work it describes, so after a crash it is
//! always accurate.
//!
//! `migration_event_log` is append-only history. Its `event_number` (an
//! identity column, assigned by the server) gives the order of events; the
//! uuid v7 `rid` records when the event happened on the machine that ran the
//! migration. Ordering never depends on clocks, so runs from machines with
//! skewed clocks still revert in the right order.
//!
//! The `rid` values are generated in Rust ([`new_rid`]), so the framework
//! does not need PostgreSQL 18's `uuidv7()`.

use sqlx::PgConnection;
use sqlx::types::Json;
use uuid::Uuid;

use crate::error::Error;
use crate::migration::{Direction, Migration, MigrationChecksum, MigrationId, Phase};

/// Name of the table with one row per migration; excluded from schema and
/// data comparison.
pub const STATE_TABLE: &str = "migration_state";
/// Name of the append-only event history; excluded from schema and data
/// comparison.
pub const EVENT_LOG_TABLE: &str = "migration_event_log";

const CREATE_TABLES: &str = "
CREATE TABLE IF NOT EXISTS migration_state (
    rid          uuid PRIMARY KEY,
    migration_id text NOT NULL UNIQUE,
    checksum     bytea NOT NULL,
    direction    text NOT NULL,
    phase        text NOT NULL,
    checkpoint   jsonb
);
CREATE TABLE IF NOT EXISTS migration_event_log (
    rid          uuid PRIMARY KEY,
    event_number bigint GENERATED ALWAYS AS IDENTITY UNIQUE,
    migration_id text NOT NULL,
    direction    text NOT NULL,
    event        text NOT NULL,
    detail       text
);
-- Tables created before event_number existed get it here; existing rows are
-- numbered in their stored order, which for an append-only log is the order
-- they were written in.
ALTER TABLE migration_event_log ADD COLUMN IF NOT EXISTS event_number bigint GENERATED ALWAYS AS IDENTITY;
CREATE UNIQUE INDEX IF NOT EXISTS migration_event_log_event_number_key ON migration_event_log (event_number);";

/// A new time-ordered primary key (uuid v7) for a bookkeeping row.
pub fn new_rid() -> Uuid {
    Uuid::now_v7()
}

/// One row of `migration_state`.
#[derive(Clone, Debug)]
pub struct MigrationStateRecord {
    /// The migration's id; may be unknown to the catalog (a newer release ran).
    pub migration_id: String,
    /// [`MigrationChecksum`] of the files when the up direction last started.
    /// Starting the down direction keeps it, so a revert that is aborted
    /// returns to the checksum the migration was applied with, and a later
    /// edit of its files is still reported.
    pub checksum: Vec<u8>,
    /// The direction that ran last.
    pub direction: Direction,
    /// The last committed phase of that direction.
    pub phase: Phase,
    /// The code's last checkpoint in this direction, if any.
    pub checkpoint: Option<serde_json::Value>,
}

impl MigrationStateRecord {
    /// The migration's up direction has completed and not been reverted.
    pub fn is_applied(&self) -> bool {
        self.direction == Direction::Up && self.phase == Phase::PostDone
    }
}

/// Events written to the event log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationEvent {
    /// The pre files of a phased direction committed.
    PreDone,
    /// The code of a phased direction finished.
    CodeDone,
    /// A direction finished.
    Completed,
    /// An abort of a half-done direction started.
    AbortStarted,
    /// An abort finished; the migration is back in the opposite direction.
    Aborted,
    /// `stamp` recorded the migration as applied without running it.
    Stamped,
}

impl MigrationEvent {
    /// The value stored in `migration_event_log.event`.
    pub const fn as_str(self) -> &'static str {
        match self {
            MigrationEvent::PreDone => "pre_done",
            MigrationEvent::CodeDone => "code_done",
            MigrationEvent::Completed => "completed",
            MigrationEvent::AbortStarted => "abort_started",
            MigrationEvent::Aborted => "aborted",
            MigrationEvent::Stamped => "stamped",
        }
    }
}

type StateRow = (String, Vec<u8>, String, String, Option<Json<serde_json::Value>>);

/// The bookkeeping tables as a whole: creating them and reading everything.
/// Writes for one migration go through [`DirectionState`].
pub struct StateTables;

impl StateTables {
    /// Create both tables if they do not exist, and bring tables created by
    /// an older version up to date.
    pub async fn create(connection: &mut PgConnection) -> Result<(), Error> {
        sqlx::raw_sql(CREATE_TABLES).execute(&mut *connection).await?;
        Ok(())
    }

    /// The state row of one migration, if it ever started.
    pub async fn load(
        connection: &mut PgConnection,
        migration: MigrationId,
    ) -> Result<Option<MigrationStateRecord>, Error> {
        let row: Option<StateRow> = sqlx::query_as(
            "SELECT migration_id, checksum, direction, phase, checkpoint FROM migration_state WHERE migration_id = $1",
        )
        .bind(migration.as_str())
        .fetch_optional(&mut *connection)
        .await?;
        row.map(MigrationStateRecord::from_row).transpose()
    }

    /// Every state row, ordered by migration id.
    pub async fn load_all(connection: &mut PgConnection) -> Result<Vec<MigrationStateRecord>, Error> {
        let rows: Vec<StateRow> = sqlx::query_as(
            "SELECT migration_id, checksum, direction, phase, checkpoint FROM migration_state ORDER BY migration_id",
        )
        .fetch_all(&mut *connection)
        .await?;
        rows.into_iter().map(MigrationStateRecord::from_row).collect()
    }

    /// Migration ids in the order their up direction last completed. Plain
    /// strings, not [`MigrationId`]s: the database may hold migrations of a
    /// newer release that this catalog does not know.
    pub async fn completion_order(connection: &mut PgConnection) -> Result<Vec<String>, Error> {
        Ok(sqlx::query_scalar(
            "SELECT migration_id FROM (
                 SELECT DISTINCT ON (migration_id) migration_id, event_number FROM migration_event_log
                 WHERE direction = 'up' AND event IN ('completed', 'stamped')
                 ORDER BY migration_id, event_number DESC
             ) AS latest_completion
             ORDER BY event_number",
        )
        .fetch_all(&mut *connection)
        .await?)
    }

    /// Replace the whole state with `applied`, recorded as stamped (used by
    /// `stamp`).
    pub async fn replace_with_applied(
        connection: &mut PgConnection,
        applied: impl IntoIterator<Item = &Migration>,
    ) -> Result<(), Error> {
        sqlx::query("DELETE FROM migration_state").execute(&mut *connection).await?;
        for migration in applied {
            let state = DirectionState::of(migration, Direction::Up);
            state.start(connection, Phase::PostDone).await?;
            state.log(connection, MigrationEvent::Stamped, None).await?;
        }
        Ok(())
    }
}

impl MigrationStateRecord {
    fn from_row(row: StateRow) -> Result<Self, Error> {
        let (migration_id, checksum, direction, phase, checkpoint) = row;
        let direction = Direction::parse(&direction).ok_or_else(|| {
            Error::InconsistentState(format!("migration {migration_id} has unknown direction `{direction}`"))
        })?;
        let phase = Phase::parse(&phase)
            .ok_or_else(|| Error::InconsistentState(format!("migration {migration_id} has unknown phase `{phase}`")))?;
        Ok(MigrationStateRecord { migration_id, checksum, direction, phase, checkpoint: checkpoint.map(|json| json.0) })
    }
}

/// The recorded progress of one migration in one direction. Every write
/// takes the connection to use, so it lands in the same transaction as the
/// work it records; that is what keeps the state accurate after a crash.
#[derive(Clone, Copy, Debug)]
pub struct DirectionState {
    migration: MigrationId,
    direction: Direction,
    checksum: MigrationChecksum,
}

impl DirectionState {
    /// The state of `migration` running in `direction`.
    pub fn of(migration: &Migration, direction: Direction) -> Self {
        DirectionState { migration: migration.id, direction, checksum: migration.checksum }
    }

    /// The migration.
    pub fn migration(&self) -> MigrationId {
        self.migration
    }

    /// The direction.
    pub fn direction(&self) -> Direction {
        self.direction
    }

    /// Start (or restart) the direction at `phase`, clearing the checkpoint.
    /// Starting up stores the checksum; starting down keeps the stored one
    /// (the files the migration was applied with), which an aborted revert
    /// returns to.
    pub async fn start(&self, connection: &mut PgConnection, phase: Phase) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO migration_state (rid, migration_id, checksum, direction, phase) VALUES ($5, $1, $2, $3, $4)
             ON CONFLICT (migration_id) DO UPDATE
             SET checksum = CASE WHEN excluded.direction = 'down' THEN migration_state.checksum ELSE excluded.checksum END,
                 direction = excluded.direction, phase = excluded.phase, checkpoint = NULL",
        )
        .bind(self.migration.as_str())
        .bind(self.checksum.as_bytes())
        .bind(self.direction.as_str())
        .bind(phase.as_str())
        .bind(new_rid())
        .execute(&mut *connection)
        .await?;
        Ok(())
    }

    /// Move to `phase` within the direction, keeping the checkpoint.
    pub async fn advance(&self, connection: &mut PgConnection, phase: Phase) -> Result<(), Error> {
        let result = sqlx::query("UPDATE migration_state SET phase = $2 WHERE migration_id = $1")
            .bind(self.migration.as_str())
            .bind(phase.as_str())
            .execute(&mut *connection)
            .await?;
        self.expect_row(result.rows_affected(), "advancing the phase")
    }

    /// Record the migration as finished in the opposite direction, keeping
    /// its checksum: an abort returns to the state before this direction.
    pub async fn return_to_opposite(&self, connection: &mut PgConnection) -> Result<(), Error> {
        let result = sqlx::query(
            "UPDATE migration_state SET direction = $2, phase = 'post_done', checkpoint = NULL WHERE migration_id = $1",
        )
        .bind(self.migration.as_str())
        .bind(self.direction.opposite().as_str())
        .execute(&mut *connection)
        .await?;
        self.expect_row(result.rows_affected(), "finishing an abort")
    }

    /// Store the code's checkpoint; call it in the same transaction as the
    /// batch it describes.
    pub async fn save_checkpoint(&self, connection: &mut PgConnection, value: serde_json::Value) -> Result<(), Error> {
        let result = sqlx::query("UPDATE migration_state SET checkpoint = $2 WHERE migration_id = $1")
            .bind(self.migration.as_str())
            .bind(Json(value))
            .execute(&mut *connection)
            .await?;
        self.expect_row(result.rows_affected(), "saving the checkpoint")
    }

    /// Append `event` (with an optional `detail`) to the event log.
    pub async fn log(
        &self,
        connection: &mut PgConnection,
        event: MigrationEvent,
        detail: Option<&str>,
    ) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO migration_event_log (rid, migration_id, direction, event, detail) VALUES ($5, $1, $2, $3, $4)",
        )
        .bind(self.migration.as_str())
        .bind(self.direction.as_str())
        .bind(event.as_str())
        .bind(detail)
        .bind(new_rid())
        .execute(&mut *connection)
        .await?;
        Ok(())
    }

    fn expect_row(&self, rows_affected: u64, action: &str) -> Result<(), Error> {
        if rows_affected == 1 {
            Ok(())
        } else {
            Err(Error::InconsistentState(format!("{action}: no state row for migration {}", self.migration)))
        }
    }
}
