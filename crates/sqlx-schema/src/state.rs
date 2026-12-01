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
//! The `rid` values are generated in Rust (`new_rid`), so the framework
//! does not need PostgreSQL 18's `uuidv7()`.

use sqlx::PgConnection;
use sqlx::types::Json;
use sqlx_schema_layout::Problems;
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
CREATE TABLE IF NOT EXISTS public.migration_state (
    rid          uuid PRIMARY KEY,
    migration_id text NOT NULL UNIQUE,
    checksum     bytea NOT NULL,
    direction    text NOT NULL,
    phase        text NOT NULL,
    checkpoint   jsonb
);
CREATE TABLE IF NOT EXISTS public.migration_event_log (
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
ALTER TABLE public.migration_event_log ADD COLUMN IF NOT EXISTS event_number bigint GENERATED ALWAYS AS IDENTITY;
CREATE UNIQUE INDEX IF NOT EXISTS migration_event_log_event_number_key ON public.migration_event_log (event_number);";

/// A new time-ordered primary key (uuid v7) for a bookkeeping row.
pub(crate) fn new_rid() -> Uuid {
    Uuid::now_v7()
}

/// One row of `migration_state`.
#[derive(Clone, Debug)]
#[non_exhaustive]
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
#[non_exhaustive]
pub enum MigrationEvent {
    /// A statement that runs outside a transaction is about to run (the
    /// detail names its file): a resume after it repairs what an
    /// interrupted run left.
    FileStarted,
    /// A numbered SQL file committed and more of the direction follows (the
    /// detail names the file).
    FileDone,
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
    /// A squashed migration was recorded as applied in place of the
    /// migrations it replaced, which ran here (the detail lists them,
    /// separated by `,`).
    Recognised,
}

impl MigrationEvent {
    /// The value stored in `migration_event_log.event`.
    pub const fn as_str(self) -> &'static str {
        match self {
            MigrationEvent::FileStarted => "file_started",
            MigrationEvent::FileDone => "file_done",
            MigrationEvent::PreDone => "pre_done",
            MigrationEvent::CodeDone => "code_done",
            MigrationEvent::Completed => "completed",
            MigrationEvent::AbortStarted => "abort_started",
            MigrationEvent::Aborted => "aborted",
            MigrationEvent::Stamped => "stamped",
            MigrationEvent::Recognised => "recognised",
        }
    }
}

type StateRow = (String, Vec<u8>, String, String, Option<Json<serde_json::Value>>);

/// The bookkeeping tables as a whole: creating them and reading everything.
/// Writes go through the runner, in the transaction of the work they record.
#[derive(Debug)]
pub struct StateTables;

impl StateTables {
    /// Create both tables if they do not exist, and bring tables created by
    /// an older version up to date. Refuses tables that cannot be trusted
    /// (see [`StateTables::check_trusted`]), before and after.
    pub(crate) async fn create(connection: &mut PgConnection) -> Result<(), Error> {
        Self::check_trusted(connection).await?;
        sqlx::raw_sql(CREATE_TABLES).execute(&mut *connection).await?;
        Self::check_trusted(connection).await
    }

    /// Whether both state tables exist in `public`.
    pub async fn exist(connection: &mut PgConnection) -> Result<bool, Error> {
        Ok(sqlx::query_scalar(
            "SELECT to_regclass('public.migration_state') IS NOT NULL
                AND to_regclass('public.migration_event_log') IS NOT NULL",
        )
        .fetch_one(&mut *connection)
        .await?)
    }

    /// Refuse state tables that another role could have prepared: whoever
    /// owns them can forge the state (skip migrations, start aborts), and a
    /// trigger or rule on them would run its owner's code with this
    /// connection's privileges on every state write. Before PostgreSQL 15
    /// every role may create tables in `public`, so the tables must belong
    /// to the current role, a role it is a member of (not merely through
    /// superuser rights), or a superuser, and carry no triggers, rules or
    /// row security. Missing tables pass.
    pub async fn check_trusted(connection: &mut PgConnection) -> Result<(), Error> {
        let problems = Self::trust_problems(connection).await?;
        problems.into_result((), Error::UntrustedStateTables)
    }

    /// What [`StateTables::check_trusted`] would refuse, plus state tables
    /// outside `public` (sqlx-schema 0.1 created them in the first schema of
    /// the `search_path`; this version would not see them and treat the
    /// database as empty). Read-only callers report these as warnings.
    pub async fn trust_problems(connection: &mut PgConnection) -> Result<Problems, Error> {
        /// Table, owner, owner trusted, triggers or rules, row security.
        type TableRow = (String, String, bool, bool, bool);
        let tables: Vec<TableRow> = sqlx::query_as(
            "SELECT c.relname::text, owner.rolname::text,
                    owner.oid = me.oid OR owner.rolsuper OR (NOT me.rolsuper AND pg_has_role(me.oid, owner.oid, 'MEMBER')),
                    c.relhastriggers OR c.relhasrules, c.relrowsecurity
             FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             JOIN pg_roles owner ON owner.oid = c.relowner
             JOIN pg_roles me ON me.rolname = current_user
             WHERE n.nspname = 'public' AND c.relname IN ('migration_state', 'migration_event_log')
             ORDER BY c.relname",
        )
        .fetch_all(&mut *connection)
        .await?;
        let mut problems = Problems::new();
        for (table, owner, owner_trusted, triggers_or_rules, row_security) in tables {
            let mut what = Vec::new();
            if !owner_trusted {
                what.push("is owned by another role");
            }
            if triggers_or_rules {
                what.push("has triggers or rules");
            }
            if row_security {
                what.push("has row security");
            }
            if !what.is_empty() {
                // Role names may hold anything, terminal escapes included.
                problems.push(format!("{table} (owner {}) {}", owner.escape_default(), what.join(", ")));
            }
        }
        let elsewhere: Vec<(String, String)> = sqlx::query_as(
            "SELECT n.nspname::text, c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE c.relname IN ('migration_state', 'migration_event_log') AND c.relkind IN ('r', 'p')
               AND n.nspname <> 'public' AND n.nspname = ANY (current_schemas(false))
             ORDER BY 1, 2",
        )
        .fetch_all(&mut *connection)
        .await?;
        for (schema, table) in elsewhere {
            let qualified = format!("{}.{table}", schema.escape_default());
            problems.push(format!(
                "{qualified} is on the search path but not in public (sqlx-schema 0.1 put the state tables in the \
                 first schema of the search path); move it with ALTER TABLE {qualified} SET SCHEMA public"
            ));
        }
        Ok(problems)
    }

    /// The state row of one migration, if it ever started.
    pub async fn load(
        connection: &mut PgConnection,
        migration: MigrationId,
    ) -> Result<Option<MigrationStateRecord>, Error> {
        let row: Option<StateRow> = sqlx::query_as(
            "SELECT migration_id, checksum, direction, phase, checkpoint FROM public.migration_state WHERE migration_id = $1",
        )
        .bind(migration.as_str())
        .fetch_optional(&mut *connection)
        .await?;
        row.map(MigrationStateRecord::from_row).transpose()
    }

    /// Every state row, ordered by migration id.
    pub async fn load_all(connection: &mut PgConnection) -> Result<Vec<MigrationStateRecord>, Error> {
        let rows: Vec<StateRow> = sqlx::query_as(
            "SELECT migration_id, checksum, direction, phase, checkpoint FROM public.migration_state ORDER BY migration_id",
        )
        .fetch_all(&mut *connection)
        .await?;
        rows.into_iter().map(MigrationStateRecord::from_row).collect()
    }

    /// Migration ids in the order their up direction last completed. Plain
    /// strings, not [`MigrationId`]s: the database may hold migrations of a
    /// newer release that this catalog does not know.
    pub async fn completion_order(connection: &mut PgConnection) -> Result<Vec<String>, Error> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT migration_id FROM (
                 SELECT DISTINCT ON (migration_id) migration_id, event_number FROM public.migration_event_log
                 WHERE direction = 'up' AND event IN ('completed', 'stamped')
                 ORDER BY migration_id, event_number DESC
             ) AS latest_completion
             ORDER BY event_number",
        )
        .fetch_all(&mut *connection)
        .await?;
        Ok(ids.into_iter().map(printable_migration_id).collect())
    }

    /// Each squashed migration recorded in place of others (the latest
    /// `recognised` event per migration), with the ids it replaced.
    pub(crate) async fn recognised_squashes(
        connection: &mut PgConnection,
    ) -> Result<Vec<(String, Vec<String>)>, Error> {
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT DISTINCT ON (migration_id) migration_id, detail FROM public.migration_event_log
             WHERE event = 'recognised' ORDER BY migration_id, event_number DESC",
        )
        .fetch_all(&mut *connection)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(migration, detail)| {
                let replaced =
                    detail.unwrap_or_default().split(',').map(|id| printable_migration_id(id.to_owned())).collect();
                (printable_migration_id(migration), replaced)
            })
            .collect())
    }

    /// Replace the whole state with `applied`, recorded as stamped (used by
    /// `stamp`).
    pub(crate) async fn replace_with_applied(
        connection: &mut PgConnection,
        applied: impl IntoIterator<Item = &Migration>,
    ) -> Result<(), Error> {
        sqlx::query("DELETE FROM public.migration_state").execute(&mut *connection).await?;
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
        let migration_id = printable_migration_id(migration_id);
        let direction = Direction::parse(&direction).ok_or_else(|| {
            Error::InconsistentState(format!(
                "migration {migration_id} has unknown direction `{}`",
                direction.escape_default()
            ))
        })?;
        let phase = Phase::parse(&phase).ok_or_else(|| {
            Error::InconsistentState(format!("migration {migration_id} has unknown phase `{}`", phase.escape_default()))
        })?;
        Ok(MigrationStateRecord { migration_id, checksum, direction, phase, checkpoint: checkpoint.map(|json| json.0) })
    }
}

/// A migration id read from the database, safe to print. Ids that are not
/// valid migration ids (anyone who can write the state tables can store
/// anything, terminal escape sequences included) are escaped; they match no
/// catalog migration either way, and are only ever reported.
fn printable_migration_id(id: String) -> String {
    if MigrationId::is_valid(&id) { id } else { id.escape_default().to_string() }
}

/// The recorded progress of one migration in one direction. Every write
/// takes the connection to use, so it lands in the same transaction as the
/// work it records; that is what keeps the state accurate after a crash.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DirectionState {
    migration: MigrationId,
    direction: Direction,
    checksum: MigrationChecksum,
}

impl DirectionState {
    /// The state of `migration` running in `direction`.
    pub(crate) fn of(migration: &Migration, direction: Direction) -> Self {
        DirectionState { migration: migration.id, direction, checksum: migration.checksum }
    }

    /// The migration.
    pub(crate) fn migration(&self) -> MigrationId {
        self.migration
    }

    /// The direction.
    pub(crate) fn direction(&self) -> Direction {
        self.direction
    }

    /// Start (or restart) the direction at `phase`, clearing the checkpoint.
    /// Starting up stores the checksum; starting down keeps the stored one
    /// (the files the migration was applied with), which an aborted revert
    /// returns to.
    pub(crate) async fn start(&self, connection: &mut PgConnection, phase: Phase) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO public.migration_state (rid, migration_id, checksum, direction, phase) VALUES ($5, $1, $2, $3, $4)
             ON CONFLICT (migration_id) DO UPDATE
             SET checksum = CASE WHEN excluded.direction = 'down' THEN migration_state.checksum ELSE excluded.checksum END,
                 direction = excluded.direction, phase = excluded.phase, checkpoint = NULL",
        )
        .bind(self.migration.as_str())
        .bind(self.checksum.as_bytes())
        .bind(self.direction.as_str())
        .bind(phase.stored())
        .bind(new_rid())
        .execute(&mut *connection)
        .await?;
        Ok(())
    }

    /// Move to `phase` within the direction, keeping the checkpoint.
    pub(crate) async fn advance(&self, connection: &mut PgConnection, phase: Phase) -> Result<(), Error> {
        let result = sqlx::query("UPDATE public.migration_state SET phase = $2 WHERE migration_id = $1")
            .bind(self.migration.as_str())
            .bind(phase.stored())
            .execute(&mut *connection)
            .await?;
        self.expect_row(result.rows_affected(), "advancing the phase")
    }

    /// Record the migration as finished in the opposite direction, keeping
    /// its checksum: an abort returns to the state before this direction.
    pub(crate) async fn return_to_opposite(&self, connection: &mut PgConnection) -> Result<(), Error> {
        let result = sqlx::query(
            "UPDATE public.migration_state SET direction = $2, phase = 'post_done', checkpoint = NULL WHERE migration_id = $1",
        )
        .bind(self.migration.as_str())
        .bind(self.direction.opposite().as_str())
        .execute(&mut *connection)
        .await?;
        self.expect_row(result.rows_affected(), "finishing an abort")
    }

    /// Store the code's checkpoint; call it in the same transaction as the
    /// batch it describes.
    pub(crate) async fn save_checkpoint(
        &self,
        connection: &mut PgConnection,
        value: serde_json::Value,
    ) -> Result<(), Error> {
        let result = sqlx::query("UPDATE public.migration_state SET checkpoint = $2 WHERE migration_id = $1")
            .bind(self.migration.as_str())
            .bind(Json(value))
            .execute(&mut *connection)
            .await?;
        self.expect_row(result.rows_affected(), "saving the checkpoint")
    }

    /// Append `event` (with an optional `detail`) to the event log.
    pub(crate) async fn log(
        &self,
        connection: &mut PgConnection,
        event: MigrationEvent,
        detail: Option<&str>,
    ) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO public.migration_event_log (rid, migration_id, direction, event, detail) VALUES ($5, $1, $2, $3, $4)",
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

    /// Whether the direction's last logged event is [`MigrationEvent::FileStarted`]
    /// for `file_name`: a run started that file's statement and did not
    /// record it.
    pub(crate) async fn started_file(&self, connection: &mut PgConnection, file_name: &str) -> Result<bool, Error> {
        let last: Option<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT direction, event, detail FROM public.migration_event_log
              WHERE migration_id = $1 ORDER BY event_number DESC LIMIT 1",
        )
        .bind(self.migration.as_str())
        .fetch_optional(&mut *connection)
        .await?;
        Ok(last.is_some_and(|(direction, event, detail)| {
            direction == self.direction.as_str()
                && event == MigrationEvent::FileStarted.as_str()
                && detail.as_deref() == Some(file_name)
        }))
    }

    fn expect_row(&self, rows_affected: u64, action: &str) -> Result<(), Error> {
        if rows_affected == 1 {
            Ok(())
        } else {
            Err(Error::InconsistentState(format!("{action}: no state row for migration {}", self.migration)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_ids_from_the_database_are_printable() {
        let row: StateRow = ("\u{1b}]0;owned\u{7}".to_owned(), vec![], "up".to_owned(), "post_done".to_owned(), None);
        let record = MigrationStateRecord::from_row(row).unwrap();
        assert!(!record.migration_id.chars().any(char::is_control), "{:?}", record.migration_id);
        assert_eq!(printable_migration_id("r1_0001_create".to_owned()), "r1_0001_create");
        let bad_phase: StateRow = ("m".to_owned(), vec![], "up".to_owned(), "\u{1b}[2J".to_owned(), None);
        let error = MigrationStateRecord::from_row(bad_phase).unwrap_err().to_string();
        assert!(!error.chars().any(char::is_control), "{error:?}");
    }
}
