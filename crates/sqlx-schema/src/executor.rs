//! Runs one direction of one migration through its phases, or aborts it.

use std::sync::Arc;

use sqlx::postgres::{PgDatabaseError, PgErrorPosition};
use sqlx::{Connection, PgConnection};

use crate::error::Error;
use crate::migration::{Direction, ExecutionMode, Migration, Phase, SqlFile};
use crate::migration_code::{FaultInjector, FaultPoint, MigrationCode, MigrationCodeResult, MigrationContext};
use crate::state::{DirectionState, MigrationEvent, StateTables};

/// A SQL file failed; carries the file name and line number.
#[derive(Debug, thiserror::Error)]
#[error("{file_name}:{line}: {source}")]
pub struct SqlFileError {
    /// The file's name inside its migration directory, e.g. `up.pre.2.sql`.
    pub file_name: &'static str,
    /// 1-based line of the failing statement, from the position PostgreSQL
    /// reports (1 when it reports none).
    pub line: usize,
    /// The database error.
    #[source]
    pub source: sqlx::Error,
}

impl SqlFileError {
    /// Find the line of the error from the character position Postgres reports.
    fn line_of(error: &sqlx::Error, sql: &str) -> usize {
        let position = error
            .as_database_error()
            .and_then(|database_error| database_error.try_downcast_ref::<PgDatabaseError>())
            .and_then(PgDatabaseError::position);
        match position {
            Some(PgErrorPosition::Original(character)) => {
                sql.chars().take(character.saturating_sub(1)).filter(|character| *character == '\n').count() + 1
            }
            _ => 1,
        }
    }
}

/// Run one SQL file. The whole file goes to the server in one message
/// (`raw_sql`), so it may contain several statements. A leading UTF-8 byte
/// order mark (which some Windows editors write) is not sent: PostgreSQL
/// would reject it as a syntax error.
pub async fn run_sql_file(connection: &mut PgConnection, file: &SqlFile) -> Result<(), SqlFileError> {
    let sql = file.sql.strip_prefix('\u{feff}').unwrap_or(file.sql);
    if sql.trim().is_empty() {
        return Ok(());
    }
    sqlx::raw_sql(sql).execute(&mut *connection).await.map(|_| ()).map_err(|source| SqlFileError {
        file_name: file.file_name,
        line: SqlFileError::line_of(&source, sql),
        source,
    })
}

async fn run_sql_files(connection: &mut PgConnection, files: &[SqlFile]) -> Result<(), SqlFileError> {
    for file in files {
        run_sql_file(connection, file).await?;
    }
    Ok(())
}

/// What the executor finds in the state table before running a direction.
enum StartingPoint {
    /// Nothing of this direction has committed.
    Fresh,
    /// Continue after this committed phase.
    After(Phase),
    /// The direction already completed.
    AlreadyDone,
}

/// Runs and aborts directions of a migration.
pub struct MigrationExecutor {
    migration: Migration,
    fault_injector: Option<Arc<FaultInjector>>,
}

impl MigrationExecutor {
    /// An executor for `migration`; `fault_injector` simulates crashes in
    /// verification and tests (`None` in production).
    pub fn new(migration: Migration, fault_injector: Option<Arc<FaultInjector>>) -> Self {
        MigrationExecutor { migration, fault_injector }
    }

    fn fail(&self, direction: Direction, source: impl Into<crate::migration_code::MigrationCodeError>) -> Error {
        Error::migration_failed(self.migration.id, direction, source)
    }

    fn state(&self, direction: Direction) -> DirectionState {
        DirectionState::of(&self.migration, direction)
    }

    fn context(&self, direction: Direction) -> MigrationContext {
        MigrationContext::new(self.state(direction), self.migration.mode(direction), self.fault_injector.clone())
    }

    fn inject(&self, direction: Direction, point: FaultPoint) -> Result<(), Error> {
        match &self.fault_injector {
            Some(injector) => {
                injector.check(self.migration.id, direction, point).map_err(|error| self.fail(direction, error))
            }
            None => Ok(()),
        }
    }

    /// Text logged with completion: which tables received new xmin values.
    fn completion_detail(&self) -> Option<String> {
        let tables = self.migration.definition.tables_receiving_new_xmin;
        (!tables.is_empty()).then(|| format!("tables receiving new xmin: {}", tables.join(", ")))
    }

    async fn starting_point(
        &self,
        connection: &mut PgConnection,
        direction: Direction,
    ) -> Result<StartingPoint, Error> {
        let id = self.migration.id;
        let Some(record) = StateTables::load(connection, id).await? else {
            return Ok(StartingPoint::Fresh);
        };
        match (record.direction == direction, record.phase) {
            (true, Phase::PostDone) => Ok(StartingPoint::AlreadyDone),
            (true, Phase::Aborting) => {
                Err(Error::refused(format!("{id} {direction} is being aborted; run abort to finish it")))
            }
            (true, phase) => Ok(StartingPoint::After(phase)),
            (false, Phase::PostDone) => Ok(StartingPoint::Fresh),
            (false, phase) => Err(Error::refused(format!(
                "{id} {} is half-done ({phase}); resume or abort it first",
                record.direction
            ))),
        }
    }

    /// Run `direction`, continuing after the last committed phase.
    pub async fn run(&self, connection: &mut PgConnection, direction: Direction) -> Result<(), Error> {
        if direction == Direction::Down && !self.migration.is_reversible() {
            return Err(Error::refused(format!(
                "migration {} has no down files and cannot be reverted",
                self.migration.id
            )));
        }
        let starting_point = self.starting_point(connection, direction).await?;
        let code = self.migration.instantiate_code();
        match (self.migration.mode(direction), starting_point) {
            (_, StartingPoint::AlreadyDone) => Ok(()),
            (ExecutionMode::SingleTransaction, StartingPoint::Fresh) => {
                self.run_single_transaction(connection, direction, code).await
            }
            (ExecutionMode::SingleTransaction, StartingPoint::After(phase)) => Err(Error::InconsistentState(format!(
                "{} {direction} runs in a single transaction but has partial progress ({phase})",
                self.migration.id
            ))),
            (ExecutionMode::Phased { .. }, StartingPoint::Fresh) => {
                self.run_phased(connection, direction, code, None).await
            }
            (ExecutionMode::Phased { .. }, StartingPoint::After(phase)) => {
                self.run_phased(connection, direction, code, Some(phase)).await
            }
        }
    }

    async fn run_single_transaction(
        &self,
        connection: &mut PgConnection,
        direction: Direction,
        code: Option<Box<dyn MigrationCode>>,
    ) -> Result<(), Error> {
        let state = self.state(direction);
        let files = self.migration.direction_files(direction);
        let context = self.context(direction);
        let detail = self.completion_detail();

        let mut transaction = connection.begin().await?;
        // The state row exists before the code runs, so the code may save
        // checkpoints; nothing of this is visible before the commit, and the
        // final upsert below clears the checkpoint again.
        state.start(&mut transaction, Phase::PreDone).await?;
        run_sql_files(&mut transaction, files.pre).await.map_err(|error| self.fail(direction, error))?;
        if let Some(code) = &code {
            run_code(code.as_ref(), &mut transaction, &context).await.map_err(|error| self.fail(direction, error))?;
        }
        run_sql_files(&mut transaction, files.post).await.map_err(|error| self.fail(direction, error))?;
        state.start(&mut transaction, Phase::PostDone).await?;
        state.log(&mut transaction, MigrationEvent::Completed, detail.as_deref()).await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn run_phased(
        &self,
        connection: &mut PgConnection,
        direction: Direction,
        code: Option<Box<dyn MigrationCode>>,
        mut last_committed: Option<Phase>,
    ) -> Result<(), Error> {
        let state = self.state(direction);
        let files = self.migration.direction_files(direction);

        if last_committed.is_none() {
            let mut transaction = connection.begin().await?;
            run_sql_files(&mut transaction, files.pre).await.map_err(|error| self.fail(direction, error))?;
            state.start(&mut transaction, Phase::PreDone).await?;
            state.log(&mut transaction, MigrationEvent::PreDone, None).await?;
            transaction.commit().await?;
            last_committed = Some(Phase::PreDone);
            self.inject(direction, FaultPoint::AfterPrePhase)?;
        }

        if last_committed == Some(Phase::PreDone) {
            if let Some(code) = &code {
                let context = self.context(direction);
                run_code(code.as_ref(), connection, &context).await.map_err(|error| self.fail(direction, error))?;
            }
            self.inject(direction, FaultPoint::AfterCodePhase)?;
            let mut transaction = connection.begin().await?;
            state.advance(&mut transaction, Phase::CodeDone).await?;
            state.log(&mut transaction, MigrationEvent::CodeDone, None).await?;
            transaction.commit().await?;
            last_committed = Some(Phase::CodeDone);
        }

        if last_committed == Some(Phase::CodeDone) {
            let detail = self.completion_detail();
            let mut transaction = connection.begin().await?;
            run_sql_files(&mut transaction, files.post).await.map_err(|error| self.fail(direction, error))?;
            state.advance(&mut transaction, Phase::PostDone).await?;
            state.log(&mut transaction, MigrationEvent::Completed, detail.as_deref()).await?;
            transaction.commit().await?;
        }
        Ok(())
    }

    /// Undo a half-done `direction`, returning the migration to the state before
    /// the direction started. May be run again after an interruption.
    pub async fn abort(&self, connection: &mut PgConnection, direction: Direction) -> Result<(), Error> {
        let id = self.migration.id;
        if !self.migration.mode(direction).is_abortable() {
            return Err(Error::refused(format!("{id} {direction} is not configured as abortable")));
        }
        let state = self.state(direction);
        let record = StateTables::load(connection, id).await?;
        let phase = match record {
            Some(record) if record.direction == direction && record.phase.is_partial() => record.phase,
            _ => {
                return Err(Error::refused(format!("{id} {direction} is not half-done, nothing to abort")));
            }
        };

        if phase != Phase::Aborting {
            let mut transaction = connection.begin().await?;
            state.advance(&mut transaction, Phase::Aborting).await?;
            state.log(&mut transaction, MigrationEvent::AbortStarted, Some(phase.as_str())).await?;
            transaction.commit().await?;
        }

        if let Some(code) = self.migration.instantiate_code() {
            let context = self.context(direction);
            code.abort(connection, &context).await.map_err(|error| self.fail(direction, error))?;
        }

        let mut transaction = connection.begin().await?;
        if let Some(abort_file) = &self.migration.direction_files(direction).abort {
            run_sql_file(&mut transaction, abort_file).await.map_err(|error| self.fail(direction, error))?;
        }
        state.return_to_opposite(&mut transaction).await?;
        state.log(&mut transaction, MigrationEvent::Aborted, None).await?;
        transaction.commit().await?;
        Ok(())
    }
}

async fn run_code(
    code: &dyn MigrationCode,
    connection: &mut PgConnection,
    context: &MigrationContext,
) -> MigrationCodeResult {
    match context.direction() {
        Direction::Up => code.up(connection, context).await,
        Direction::Down => code.down(connection, context).await,
    }
}
