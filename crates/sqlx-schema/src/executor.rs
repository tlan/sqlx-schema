//! Runs one direction of one migration through its phases, or aborts it.

use std::sync::Arc;

use sqlx::postgres::{PgDatabaseError, PgErrorPosition};
use sqlx::{Connection, PgConnection};

use crate::error::Error;
use crate::migration::{Direction, ExecutionMode, Migration, Phase, SqlFile};
use crate::migration_code::{FaultInjector, FaultPoint, MigrationCode, MigrationCodeResult, MigrationContext};
use crate::sql_text::{ObjectName, OutsideTransaction};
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
pub(crate) async fn run_sql_file(connection: &mut PgConnection, file: &SqlFile) -> Result<(), SqlFileError> {
    let sql = file.sql.strip_prefix('\u{feff}').unwrap_or(file.sql);
    if sql.trim().is_empty() {
        return Ok(());
    }
    reset_session(connection).await.map_err(|source| SqlFileError { file_name: file.file_name, line: 1, source })?;
    sqlx::raw_sql(sql).execute(&mut *connection).await.map(|_| ()).map_err(|source| SqlFileError {
        file_name: file.file_name,
        line: SqlFileError::line_of(&source, sql),
        source,
    })
}

/// Give the next file or code, or the state write after one, the session's
/// own `search_path` and role. A `SET` (not `SET LOCAL`) in an earlier file
/// would otherwise reach it on a first run but not after a resume, which
/// starts a new session; it would reach the migrations after this one; and
/// the state tables would be written by a role the file chose, which may
/// have no rights on them.
pub(crate) async fn reset_session(connection: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(RESET_SESSION).execute(connection).await.map(|_| ())
}

/// What [`reset_session`] runs; a squash puts it between originals it
/// merges into one file, where the runner ran it before each.
pub(crate) const RESET_SESSION: &str = "RESET SESSION AUTHORIZATION; RESET ROLE; RESET search_path;";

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

/// How far a direction got: what committed before this run.
struct Progress {
    /// Something of the direction committed (its state row is this direction's).
    started: bool,
    /// The run continues one that stopped: the next file may have run partly
    /// (a statement outside a transaction), so it is repaired before it runs.
    resuming: bool,
    /// The first pre file not committed.
    next_pre: usize,
    /// The code ran (in one transaction: the last pre file, the code and the first post file).
    code_done: bool,
    /// The first post file not committed.
    next_post: usize,
}

/// Which numbered file of a direction: its 1-based number among the pre or
/// the post files.
#[derive(Clone, Copy)]
enum FilePosition {
    Pre(u32),
    Post(u32),
}

impl FilePosition {
    /// After the run recorded that it starts the file's statement.
    fn started(self) -> FaultPoint {
        match self {
            FilePosition::Pre(number) => FaultPoint::StartedPreFile(number),
            FilePosition::Post(number) => FaultPoint::StartedPostFile(number),
        }
    }

    /// Partway through the file's statement.
    fn interrupted(self) -> FaultPoint {
        match self {
            FilePosition::Pre(number) => FaultPoint::InterruptedPreFile(number),
            FilePosition::Post(number) => FaultPoint::InterruptedPostFile(number),
        }
    }

    /// After the file's statement, before it is recorded.
    fn unrecorded(self) -> FaultPoint {
        match self {
            FilePosition::Pre(number) => FaultPoint::UnrecordedPreFile(number),
            FilePosition::Post(number) => FaultPoint::UnrecordedPostFile(number),
        }
    }
}

/// A count of files as stored in a [`Phase`].
fn file_count(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// Runs and aborts directions of a migration.
pub(crate) struct MigrationExecutor {
    migration: Migration,
    fault_injector: Option<Arc<FaultInjector>>,
}

impl MigrationExecutor {
    /// An executor for `migration`; `fault_injector` simulates crashes in
    /// verification and tests (`None` in production).
    pub(crate) fn new(migration: Migration, fault_injector: Option<Arc<FaultInjector>>) -> Self {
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

    /// Run `direction`, continuing after the last committed part.
    pub(crate) async fn run(&self, connection: &mut PgConnection, direction: Direction) -> Result<(), Error> {
        if direction == Direction::Down && !self.migration.is_reversible() {
            return Err(Error::NotReversible(self.migration.id));
        }
        let last_committed = match self.starting_point(connection, direction).await? {
            StartingPoint::AlreadyDone => return Ok(()),
            StartingPoint::Fresh => None,
            StartingPoint::After(phase) => Some(phase),
        };
        let progress = self.progress(direction, last_committed)?;
        let code = self.migration.instantiate_code();
        match self.migration.mode(direction) {
            ExecutionMode::SingleTransaction => {
                self.run_single_transaction(connection, direction, code, progress).await
            }
            ExecutionMode::Phased { .. } => self.run_phased(connection, direction, code, progress).await,
        }
    }

    /// Where `direction` continues after `last_committed`, checked against
    /// its mode and files.
    fn progress(&self, direction: Direction, last_committed: Option<Phase>) -> Result<Progress, Error> {
        let files = self.migration.direction_files(direction);
        let single = self.migration.mode(direction) == ExecutionMode::SingleTransaction;
        let last_pre_outside = match files.pre.last() {
            Some(file) => self.outside_transaction(file)?.is_some(),
            None => false,
        };
        let count = |count: u32| usize::try_from(count).unwrap_or(usize::MAX);
        let resumed = |next_pre: usize, code_done: bool, next_post: usize| Progress {
            started: true,
            resuming: true,
            next_pre,
            code_done,
            next_post,
        };
        let progress = match last_committed {
            None => Some(Progress { started: false, resuming: false, next_pre: 0, code_done: false, next_post: 0 }),
            Some(Phase::PreFile(done)) if count(done) < files.pre.len() => Some(resumed(count(done), false, 0)),
            // In one transaction's mode a last pre file that runs outside a
            // transaction is recorded on its own, before the code's transaction.
            Some(Phase::PreFile(done)) if single && count(done) == files.pre.len() && last_pre_outside => {
                Some(resumed(count(done), false, 0))
            }
            Some(Phase::PreDone) if !single => Some(resumed(files.pre.len(), false, 0)),
            Some(Phase::CodeDone) => Some(resumed(files.pre.len(), true, 0)),
            Some(Phase::PostFile(done)) if count(done) < files.post.len() => {
                Some(resumed(files.pre.len(), true, count(done)))
            }
            Some(_) => None,
        };
        progress.ok_or_else(|| {
            Error::InconsistentState(format!(
                "{} {direction} has partial progress ({}) that does not fit its mode and files",
                self.migration.id,
                last_committed.map(Phase::stored).unwrap_or_default()
            ))
        })
    }

    /// Whether `file` runs outside a transaction (a statement PostgreSQL
    /// refuses in one); the catalog has checked it can.
    fn outside_transaction(&self, file: &SqlFile) -> Result<Option<OutsideTransaction>, Error> {
        crate::sql_text::outside_transaction(file.sql)
            .map_err(|problem| Error::refused(format!("{}/{}: {problem}", self.migration.id, file.file_name)))
    }

    /// Run `file` and record `phase` with it (`event` in the log, naming
    /// the file unless the direction completed), in a transaction of its
    /// own. A statement PostgreSQL refuses in a transaction runs without
    /// one and is recorded right after; when the run resumes there, what an
    /// interrupted run left is repaired first.
    async fn commit_file(
        &self,
        connection: &mut PgConnection,
        direction: Direction,
        file: Option<(&SqlFile, FilePosition)>,
        progress: &mut Progress,
        phase: Phase,
        event: MigrationEvent,
    ) -> Result<(), Error> {
        let state = self.state(direction);
        let outside = match file {
            Some((file, _)) => self.outside_transaction(file)?,
            None => None,
        };
        if let (Some((file, position)), Some(statement)) = (file, &outside) {
            // The precheck and the repair resolve the file's names as it will.
            reset_session(connection).await?;
            // Repair only after a run that started this statement: a statement
            // that failed before it could do anything (e.g. a name already
            // taken) runs again and fails again, instead of counting as done.
            let started = progress.resuming && state.started_file(connection, file.file_name).await?;
            let run = if started {
                repair_outside_transaction(connection, statement).await.map_err(|error| self.fail(direction, error))?
            } else {
                true
            };
            if run {
                let can_succeed =
                    match precheck(connection, statement).await.map_err(|error| self.fail(direction, error))? {
                        Precheck::CanSucceed => true,
                        Precheck::Fails => false,
                        Precheck::Refused(reason) => {
                            return Err(Error::refused(format!(
                                "{} {direction}: {}: {reason}",
                                self.migration.id, file.file_name
                            )));
                        }
                    };
                if !progress.started || (can_succeed && !started) {
                    // Recorded before the statement: should it fail or stop,
                    // the direction is half-done, and a resume reruns it.
                    let mut transaction = connection.begin().await?;
                    if !progress.started {
                        state.start(&mut transaction, Phase::PreFile(0)).await?;
                    }
                    let records_start = can_succeed && !started;
                    if records_start {
                        state.log(&mut transaction, MigrationEvent::FileStarted, Some(file.file_name)).await?;
                    }
                    transaction.commit().await?;
                    progress.started = true;
                    if records_start {
                        self.inject(direction, position.started())?;
                    }
                }
                self.run_outside_transaction(connection, direction, file, statement, position).await?;
            }
            self.inject(direction, position.unrecorded())?;
        }
        let mut transaction = connection.begin().await?;
        if let (Some((file, _)), None) = (file, &outside) {
            run_sql_file(&mut transaction, file).await.map_err(|error| self.fail(direction, error))?;
        }
        // The state is written by the session's own role, whatever the file
        // (or the code, or a statement outside a transaction) set.
        reset_session(&mut transaction).await?;
        if progress.started {
            state.advance(&mut transaction, phase).await?;
        } else {
            state.start(&mut transaction, phase).await?;
        }
        let detail = match event {
            MigrationEvent::Completed => self.completion_detail(),
            MigrationEvent::FileDone => file.map(|(file, _)| file.file_name.to_owned()),
            _ => None,
        };
        state.log(&mut transaction, event, detail.as_deref()).await?;
        transaction.commit().await?;
        progress.started = true;
        progress.resuming = false;
        Ok(())
    }

    /// Run `file`, whose `statement` runs outside a transaction; a fault
    /// injector may interrupt it partway.
    async fn run_outside_transaction(
        &self,
        connection: &mut PgConnection,
        direction: Direction,
        file: &SqlFile,
        statement: &OutsideTransaction,
        position: FilePosition,
    ) -> Result<(), Error> {
        let point = position.interrupted();
        let session = self
            .fault_injector
            .as_ref()
            .and_then(|injector| injector.interruption(self.migration.id, direction, point));
        let Some(session) = session else {
            return run_sql_file(connection, file).await.map_err(|error| self.fail(direction, error));
        };
        if interrupt_statement(connection, file, statement, session)
            .await
            .map_err(|error| self.fail(direction, error))?
        {
            self.inject(direction, point)?;
        }
        Ok(())
    }

    /// The pre files before `before` (exclusive), each committed on its own.
    async fn commit_pre_files(
        &self,
        connection: &mut PgConnection,
        direction: Direction,
        progress: &mut Progress,
        before: usize,
    ) -> Result<(), Error> {
        let files = self.migration.direction_files(direction);
        while progress.next_pre < before {
            let Some(file) = files.pre.get(progress.next_pre) else { break };
            let done = file_count(progress.next_pre + 1);
            let (phase, event) = (Phase::PreFile(done), MigrationEvent::FileDone);
            self.commit_file(connection, direction, Some((file, FilePosition::Pre(done))), progress, phase, event)
                .await?;
            progress.next_pre += 1;
            self.inject(direction, FaultPoint::AfterPreFile(done))?;
        }
        Ok(())
    }

    /// The post files from `progress.next_post` on, each committed on its
    /// own; the last completes the direction.
    async fn commit_post_files(
        &self,
        connection: &mut PgConnection,
        direction: Direction,
        progress: &mut Progress,
    ) -> Result<(), Error> {
        let files = self.migration.direction_files(direction);
        while let Some(file) = files.post.get(progress.next_post) {
            let done = file_count(progress.next_post + 1);
            let last = progress.next_post + 1 == files.post.len();
            let (phase, event) = if last {
                (Phase::PostDone, MigrationEvent::Completed)
            } else {
                (Phase::PostFile(done), MigrationEvent::FileDone)
            };
            self.commit_file(connection, direction, Some((file, FilePosition::Post(done))), progress, phase, event)
                .await?;
            progress.next_post += 1;
            if !last {
                self.inject(direction, FaultPoint::AfterPostFile(done))?;
            }
        }
        Ok(())
    }

    /// One transaction for the last pre file, the code and the first post
    /// file; the pre files before it and the post files after it commit on
    /// their own, and so does a statement among them that runs outside a
    /// transaction.
    async fn run_single_transaction(
        &self,
        connection: &mut PgConnection,
        direction: Direction,
        code: Option<Box<dyn MigrationCode>>,
        mut progress: Progress,
    ) -> Result<(), Error> {
        let files = self.migration.direction_files(direction);
        let state = self.state(direction);
        let joins = |file: Option<&SqlFile>| -> Result<bool, Error> {
            Ok(match file {
                Some(file) => self.outside_transaction(file)?.is_none(),
                None => false,
            })
        };
        let group_pre = if joins(files.pre.last())? { files.pre.len() - 1 } else { files.pre.len() };
        let group_post = usize::from(joins(files.post.first())?);
        self.commit_pre_files(connection, direction, &mut progress, group_pre).await?;
        if !progress.code_done {
            let context = self.context(direction);
            let completes = files.post.len() == group_post;
            let mut transaction = connection.begin().await?;
            // The state row exists before the code runs, so the code may save
            // checkpoints; nothing of this is visible before the commit, and the
            // final upsert below clears the checkpoint again.
            state.start(&mut transaction, Phase::PreDone).await?;
            run_sql_files(&mut transaction, files.pre.get(group_pre..).unwrap_or_default())
                .await
                .map_err(|error| self.fail(direction, error))?;
            if let Some(code) = &code {
                run_code(code.as_ref(), &mut transaction, &context)
                    .await
                    .map_err(|error| self.fail(direction, error))?;
            }
            run_sql_files(&mut transaction, files.post.get(..group_post).unwrap_or_default())
                .await
                .map_err(|error| self.fail(direction, error))?;
            reset_session(&mut transaction).await?;
            if completes {
                state.start(&mut transaction, Phase::PostDone).await?;
                let detail = self.completion_detail();
                state.log(&mut transaction, MigrationEvent::Completed, detail.as_deref()).await?;
            } else if group_post == 1 {
                state.start(&mut transaction, Phase::PostFile(1)).await?;
                let detail = files.post.first().map(|file| file.file_name);
                state.log(&mut transaction, MigrationEvent::FileDone, detail).await?;
            } else {
                state.start(&mut transaction, Phase::CodeDone).await?;
                state.log(&mut transaction, MigrationEvent::CodeDone, None).await?;
            }
            transaction.commit().await?;
            progress = Progress {
                started: true,
                resuming: false,
                next_pre: files.pre.len(),
                code_done: true,
                next_post: group_post,
            };
            if completes {
                return Ok(());
            }
            self.inject(
                direction,
                if group_post == 1 { FaultPoint::AfterPostFile(1) } else { FaultPoint::AfterCodePhase },
            )?;
        }
        self.commit_post_files(connection, direction, &mut progress).await
    }

    async fn run_phased(
        &self,
        connection: &mut PgConnection,
        direction: Direction,
        code: Option<Box<dyn MigrationCode>>,
        mut progress: Progress,
    ) -> Result<(), Error> {
        let files = self.migration.direction_files(direction);
        if progress.next_pre < files.pre.len() || !progress.started {
            self.commit_pre_files(connection, direction, &mut progress, files.pre.len().saturating_sub(1)).await?;
            let last = files
                .pre
                .get(progress.next_pre)
                .map(|file| (file, FilePosition::Pre(file_count(progress.next_pre + 1))));
            self.commit_file(connection, direction, last, &mut progress, Phase::PreDone, MigrationEvent::PreDone)
                .await?;
            progress.next_pre = files.pre.len();
            self.inject(direction, FaultPoint::AfterPrePhase)?;
        }

        if !progress.code_done {
            if let Some(code) = &code {
                let context = self.context(direction);
                run_code(code.as_ref(), connection, &context).await.map_err(|error| self.fail(direction, error))?;
            }
            self.inject(direction, FaultPoint::AfterCodePhase)?;
            self.commit_file(connection, direction, None, &mut progress, Phase::CodeDone, MigrationEvent::CodeDone)
                .await?;
            progress.code_done = true;
        }

        if files.post.is_empty() {
            return self
                .commit_file(connection, direction, None, &mut progress, Phase::PostDone, MigrationEvent::Completed)
                .await;
        }
        self.commit_post_files(connection, direction, &mut progress).await
    }

    /// Whether `direction`'s last event started the statement of a post file
    /// that runs outside a transaction: it may have changed the database
    /// (its phase does not show it), and an abort does not undo post files.
    /// A `VACUUM` or plain `REINDEX` does not count: stopped or failed, it
    /// changed nothing an abort would have to undo.
    pub(crate) async fn started_post_statement(
        &self,
        connection: &mut PgConnection,
        direction: Direction,
    ) -> Result<bool, Error> {
        let state = self.state(direction);
        for file in self.migration.direction_files(direction).post {
            let changes = match self.outside_transaction(file)? {
                None | Some(OutsideTransaction::Vacuum | OutsideTransaction::Reindex { concurrently: false, .. }) => {
                    false
                }
                Some(_) => true,
            };
            if changes && state.started_file(connection, file.file_name).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Before an abort, bring a pre file's statement that runs outside a
    /// transaction and was interrupted partway (the direction's last event
    /// started it) to not run or done, so the abort code and file need not
    /// know the states between: an invalid index or reindex leftovers are
    /// dropped, a pending detach is finished, an index a drop left invalid
    /// is dropped.
    async fn settle_interrupted_statement(
        &self,
        connection: &mut PgConnection,
        direction: Direction,
    ) -> Result<(), Error> {
        let state = self.state(direction);
        reset_session(connection).await?;
        for file in self.migration.direction_files(direction).pre {
            let Some(statement) = self.outside_transaction(file)? else { continue };
            if !state.started_file(connection, file.file_name).await? {
                continue;
            }
            let still_runs = repair_outside_transaction(connection, &statement)
                .await
                .map_err(|error| self.fail(direction, error))?;
            if let (true, OutsideTransaction::DropIndex { index }) = (still_runs, &statement) {
                let invalid: Option<bool> = sqlx::query_scalar(
                    "SELECT NOT indisvalid FROM pg_catalog.pg_index WHERE indexrelid = pg_catalog.to_regclass($1)",
                )
                .bind(index.sql())
                .fetch_optional(&mut *connection)
                .await?;
                if invalid == Some(true) {
                    run_sql_file(connection, file).await.map_err(|error| self.fail(direction, error))?;
                }
            }
            return Ok(());
        }
        Ok(())
    }

    /// Undo a half-done `direction`, returning the migration to the state before
    /// the direction started. May be run again after an interruption.
    pub(crate) async fn abort(&self, connection: &mut PgConnection, direction: Direction) -> Result<(), Error> {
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

        if phase != Phase::Aborting && !phase.can_abort(self.migration.mode(direction)) {
            return Err(Error::refused(format!(
                "{id} {direction} has committed post files ({phase}); the abort cannot undo them, resume it instead"
            )));
        }
        if phase != Phase::Aborting && self.started_post_statement(connection, direction).await? {
            return Err(Error::refused(format!(
                "{id} {direction} started a post file's statement; the abort cannot undo post files, resume it instead"
            )));
        }
        if phase != Phase::Aborting {
            // Still known only from the last event, which the next one hides.
            self.settle_interrupted_statement(connection, direction).await?;
            let mut transaction = connection.begin().await?;
            state.advance(&mut transaction, Phase::Aborting).await?;
            state.log(&mut transaction, MigrationEvent::AbortStarted, Some(&phase.stored())).await?;
            transaction.commit().await?;
        }

        if let Some(code) = self.migration.instantiate_code() {
            let context = self.context(direction);
            reset_session(connection).await?;
            code.abort(connection, &context).await.map_err(|error| self.fail(direction, error))?;
        }

        let mut transaction = connection.begin().await?;
        if let Some(abort_file) = &self.migration.direction_files(direction).abort {
            run_sql_file(&mut transaction, abort_file).await.map_err(|error| self.fail(direction, error))?;
        }
        reset_session(&mut transaction).await?;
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
    reset_session(connection).await?;
    match context.direction() {
        Direction::Up => code.up(connection, context).await,
        Direction::Down => code.down(connection, context).await,
    }
}

/// What the catalog shows about a statement that runs outside a
/// transaction, before it runs.
enum Precheck {
    /// It can succeed (an index name still free, an index or partition
    /// there to drop or detach): the run records that it started it, so a
    /// resume repairs what an interruption leaves.
    CanSucceed,
    /// It fails before changing anything (or does nothing, with `IF [NOT]
    /// EXISTS`): it runs without that record, so a resume runs it again
    /// instead of taking it for done.
    Fails,
    /// What is there would make the statement "succeed" wrongly or the
    /// repair drop what the migration did not make: an invalid index of
    /// that name on the table, leftovers of an earlier reindex.
    Refused(String),
}

/// See [`Precheck`].
async fn precheck(connection: &mut PgConnection, statement: &OutsideTransaction) -> Result<Precheck, sqlx::Error> {
    let can = |can: bool| if can { Precheck::CanSucceed } else { Precheck::Fails };
    match statement {
        OutsideTransaction::CreateIndex { index, table } => {
            let (taken, invalid_on_table): (bool, bool) = sqlx::query_as(
                "SELECT EXISTS (SELECT FROM pg_catalog.pg_class t
                           JOIN pg_catalog.pg_class c ON c.relnamespace = t.relnamespace AND c.relname = $2
                          WHERE t.oid = pg_catalog.to_regclass($1)),
                        EXISTS (SELECT FROM pg_catalog.pg_class t
                           JOIN pg_catalog.pg_class c ON c.relnamespace = t.relnamespace AND c.relname = $2
                           JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid AND i.indrelid = t.oid
                          WHERE t.oid = pg_catalog.to_regclass($1) AND NOT i.indisvalid)",
            )
            .bind(table.sql())
            .bind(index)
            .fetch_one(&mut *connection)
            .await?;
            if invalid_on_table {
                return Ok(Precheck::Refused(format!(
                    "an invalid index {index} is already on {table} (left by a failed build?); drop it first",
                    index = crate::schema::quote::identifier(index)
                )));
            }
            Ok(can(!taken))
        }
        OutsideTransaction::DropIndex { index } => {
            let exists: bool = sqlx::query_scalar("SELECT pg_catalog.to_regclass($1) IS NOT NULL")
                .bind(index.sql())
                .fetch_one(&mut *connection)
                .await?;
            Ok(can(exists))
        }
        OutsideTransaction::DetachPartition { parent, partition } => {
            if !detaches_concurrently(connection).await? {
                // PostgreSQL 13 rejects the statement itself.
                return Ok(Precheck::Fails);
            }
            let attached: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_catalog.pg_inherits
                  WHERE inhrelid = pg_catalog.to_regclass($1) AND inhparent = pg_catalog.to_regclass($2)
                    AND NOT inhdetachpending)",
            )
            .bind(partition.sql())
            .bind(parent.sql())
            .fetch_one(&mut *connection)
            .await?;
            Ok(can(attached))
        }
        // A plain REINDEX leaves nothing a repair would mistake: run again.
        OutsideTransaction::Reindex { concurrently: false, .. } => Ok(Precheck::CanSucceed),
        OutsideTransaction::Reindex { table, name, concurrently: true } => {
            if let Some(owned) = reindexed_table_not_owned(connection, *table, name).await? {
                return Ok(Precheck::Refused(not_owner_refusal(name, &owned)));
            }
            if *table && toast_needs_superuser(connection, name).await? {
                return Ok(Precheck::Refused(format!(
                    "REINDEX TABLE CONCURRENTLY {name} also reindexes its TOAST table, and an interrupted one \
                     leaves an index there, in the pg_toast schema, that roles other than superusers normally \
                     cannot drop; reindex its indexes with REINDEX INDEX CONCURRENTLY, or run the migration as a \
                     superuser"
                )));
            }
            let leftovers = reindex_leftovers(connection, *table, name).await?;
            if leftovers.is_empty() {
                return Ok(Precheck::CanSucceed);
            }
            Ok(Precheck::Refused(leftovers_refusal(&leftovers)))
        }
        OutsideTransaction::Vacuum => Ok(Precheck::CanSucceed),
    }
}

/// Why `REINDEX CONCURRENTLY` of `name` is refused: the session does not
/// own `owned` (a table name read from the catalog, so escaped).
fn not_owner_refusal(name: &ObjectName, owned: &str) -> String {
    format!(
        "REINDEX CONCURRENTLY of {name} needs to be run by the owner of {owned}: only the owner can drop the \
         invalid indexes an interrupted one leaves (PostgreSQL 17+ lets a role with MAINTAIN reindex)",
        owned = crate::error::printable(owned)
    )
}

/// Why `REINDEX CONCURRENTLY` is refused: an earlier one left `leftovers`
/// (schema and index names read from the catalog, so escaped).
fn leftovers_refusal(leftovers: &[(String, String)]) -> String {
    let names: Vec<String> = leftovers
        .iter()
        .map(|(schema, index)| {
            crate::error::printable(&ObjectName { schema: Some(schema.clone()), name: index.clone() }.sql())
        })
        .collect();
    format!("invalid indexes left by an earlier REINDEX CONCURRENTLY ({}); drop them first", names.join(", "))
}

/// A table (quoted) whose indexes `REINDEX CONCURRENTLY` of `name` (a
/// table when `table`, else an index; partitions too) rebuilds and whose
/// owner the session is not: it could not drop the leftovers of an
/// interruption.
async fn reindexed_table_not_owned(
    connection: &mut PgConnection,
    table: bool,
    name: &ObjectName,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "WITH named AS (
             SELECT pg_catalog.to_regclass($1)::oid AS oid
             UNION
             SELECT tree.relid FROM pg_catalog.pg_partition_tree(pg_catalog.to_regclass($1)) tree
         ), tables AS (
             SELECT oid FROM named WHERE $2 AND oid IS NOT NULL
             UNION
             SELECT x.indrelid FROM pg_catalog.pg_index x WHERE NOT $2 AND x.indexrelid IN (SELECT oid FROM named)
         )
         SELECT pg_catalog.quote_ident(n.nspname) || '.' || pg_catalog.quote_ident(c.relname)
           FROM pg_catalog.pg_class c
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
          WHERE c.oid IN (SELECT oid FROM tables) AND NOT pg_catalog.pg_has_role(c.relowner, 'USAGE')
          ORDER BY 1
          LIMIT 1",
    )
    .bind(name.sql())
    .bind(table)
    .fetch_optional(&mut *connection)
    .await
}

/// Whether `table` (or a partition of it) has a TOAST table while the
/// session is not a superuser: only a superuser can drop the invalid index
/// an interrupted `REINDEX TABLE CONCURRENTLY` leaves on it (in `pg_toast`).
async fn toast_needs_superuser(connection: &mut PgConnection, table: &ObjectName) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT NOT COALESCE((SELECT r.rolsuper FROM pg_catalog.pg_roles r WHERE r.rolname = current_user), false)
            AND EXISTS (SELECT FROM pg_catalog.pg_class c
                         WHERE c.reltoastrelid <> 0
                           AND c.oid IN (SELECT pg_catalog.to_regclass($1)::oid
                                         UNION
                                         SELECT tree.relid
                                           FROM pg_catalog.pg_partition_tree(pg_catalog.to_regclass($1)) tree))",
    )
    .bind(table.sql())
    .fetch_one(&mut *connection)
    .await
}

/// Whether the server has `DETACH PARTITION ... CONCURRENTLY` (PostgreSQL 14+).
async fn detaches_concurrently(connection: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT pg_catalog.current_setting('server_version_num')::int >= 140000")
        .fetch_one(&mut *connection)
        .await
}

/// The invalid `_ccnew`/`_ccold` indexes an interrupted `REINDEX
/// CONCURRENTLY` of `name` (a table when `table`, else an index) leaves:
/// on its tables, their partitions (PostgreSQL 14+ reindexes those too) and
/// their TOAST tables.
async fn reindex_leftovers(
    connection: &mut PgConnection,
    table: bool,
    name: &ObjectName,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as(
        "WITH named AS (
             -- The relation and, when partitioned, its partitions.
             SELECT pg_catalog.to_regclass($1)::oid AS oid
             UNION
             SELECT tree.relid FROM pg_catalog.pg_partition_tree(pg_catalog.to_regclass($1)) tree
         ), tables AS (
             SELECT oid FROM named WHERE $2 AND oid IS NOT NULL
             UNION
             SELECT x.indrelid FROM pg_catalog.pg_index x WHERE NOT $2 AND x.indexrelid IN (SELECT oid FROM named)
         ), with_toast AS (
             SELECT oid FROM tables
             UNION
             SELECT c.reltoastrelid FROM pg_catalog.pg_class c JOIN tables USING (oid) WHERE c.reltoastrelid <> 0
         )
         SELECT n.nspname::text, c.relname::text
           FROM pg_catalog.pg_index i
           JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
          WHERE NOT i.indisvalid
            AND c.relname ~ '_cc(new|old)[0-9]*$'
            AND i.indrelid IN (SELECT oid FROM with_toast)",
    )
    .bind(name.sql())
    .bind(table)
    .fetch_all(&mut *connection)
    .await
}

/// Before a statement that runs outside a transaction is run again after a
/// run that started it, repair what that run left. Returns whether the
/// statement still has to run.
async fn repair_outside_transaction(
    connection: &mut PgConnection,
    statement: &OutsideTransaction,
) -> Result<bool, sqlx::Error> {
    match statement {
        OutsideTransaction::CreateIndex { index, table } => {
            // The index goes in its table's schema; the name was free when
            // the interrupted run started, so an index of that name on the
            // table is the one it built.
            let found: Option<(bool, String)> = sqlx::query_as(
                "SELECT i.indisvalid, n.nspname::text
                   FROM pg_catalog.pg_class t
                   JOIN pg_catalog.pg_class c ON c.relnamespace = t.relnamespace AND c.relname = $2
                   JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid AND i.indrelid = t.oid
                   JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                  WHERE t.oid = pg_catalog.to_regclass($1)",
            )
            .bind(table.sql())
            .bind(index)
            .fetch_optional(&mut *connection)
            .await?;
            match found {
                None => Ok(true),
                Some((true, _)) => Ok(false),
                Some((false, schema)) => {
                    let name = ObjectName { schema: Some(schema), name: index.clone() };
                    drop_index_concurrently(connection, &name).await?;
                    Ok(true)
                }
            }
        }
        OutsideTransaction::DropIndex { index } => {
            let exists: bool = sqlx::query_scalar("SELECT pg_catalog.to_regclass($1) IS NOT NULL")
                .bind(index.sql())
                .fetch_one(&mut *connection)
                .await?;
            Ok(exists)
        }
        // Interrupted, a plain REINDEX of a partitioned relation has rebuilt
        // some partitions' indexes; the others are as before.
        OutsideTransaction::Reindex { concurrently: false, .. } => Ok(true),
        OutsideTransaction::Reindex { table, name, concurrently: true } => {
            // The precheck refused leftovers from before the run.
            for (schema, index) in reindex_leftovers(connection, *table, name).await? {
                drop_index_concurrently(connection, &ObjectName { schema: Some(schema), name: index }).await?;
            }
            Ok(true)
        }
        OutsideTransaction::DetachPartition { parent, partition } => {
            // The partition was attached when the interrupted run started.
            if !detaches_concurrently(connection).await? {
                return Ok(true);
            }
            let pending: Option<bool> = sqlx::query_scalar(
                "SELECT inhdetachpending FROM pg_catalog.pg_inherits
                  WHERE inhrelid = pg_catalog.to_regclass($1) AND inhparent = pg_catalog.to_regclass($2)",
            )
            .bind(partition.sql())
            .bind(parent.sql())
            .fetch_optional(&mut *connection)
            .await?;
            match pending {
                None => Ok(false),
                Some(false) => Ok(true),
                Some(true) => {
                    let finalize = format!("ALTER TABLE {parent} DETACH PARTITION {partition} FINALIZE");
                    sqlx::raw_sql(sqlx::AssertSqlSafe(finalize)).execute(&mut *connection).await?;
                    Ok(false)
                }
            }
        }
        OutsideTransaction::Vacuum => Ok(true),
    }
}

/// Run `file` (whose statement is `statement`) while a second session at
/// `session` holds a `ROW EXCLUSIVE` lock on the statement's table, and
/// cancel it once it waits for that lock: after its first commit, as a crash
/// there would leave it. Returns whether it was cancelled; a statement that
/// never waits runs to the end.
async fn interrupt_statement(
    connection: &mut PgConnection,
    file: &SqlFile,
    statement: &OutsideTransaction,
    session: &sqlx::postgres::PgConnectOptions,
) -> Result<bool, sqlx::Error> {
    reset_session(connection).await?;
    let Some(table) = lock_target(connection, statement).await? else {
        run_sql_file(connection, file).await.map_err(|error| error.source)?;
        return Ok(false);
    };
    let process: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()").fetch_one(&mut *connection).await?;
    let mut blocker = PgConnection::connect_with(session).await?;
    let lock = format!("BEGIN; LOCK TABLE {table} IN ROW EXCLUSIVE MODE");
    sqlx::raw_sql(sqlx::AssertSqlSafe(lock)).execute(&mut blocker).await?;

    /// Which finished first.
    enum Outcome {
        Ran(Result<(), SqlFileError>),
        Waited(Result<bool, sqlx::Error>),
    }
    let run = run_sql_file(connection, file);
    tokio::pin!(run);
    let outcome = tokio::select! {
        ran = &mut run => Outcome::Ran(ran),
        waited = cancel_once_waiting(&mut blocker, process) => Outcome::Waited(waited),
    };
    let released = sqlx::raw_sql("ROLLBACK").execute(&mut blocker).await;
    let ran = match outcome {
        Outcome::Ran(ran) => ran,
        Outcome::Waited(cancelled) => {
            let ran = run.await;
            if cancelled? {
                released?;
                blocker.close().await?;
                return match ran {
                    Err(error) if is_cancellation(&error.source) => Ok(true),
                    Err(error) => Err(error.source),
                    // It finished before the cancel reached it.
                    Ok(()) => Ok(false),
                };
            }
            ran
        }
    };
    released?;
    blocker.close().await?;
    ran.map_err(|error| error.source)?;
    Ok(false)
}

/// Whether `error` is PostgreSQL's `query_canceled`.
fn is_cancellation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database) if database.code().as_deref() == Some("57014"))
}

/// Wait (up to a minute) until the backend `process` is blocked by this
/// session, then cancel its statement. Returns whether it did.
async fn cancel_once_waiting(blocker: &mut PgConnection, process: i32) -> Result<bool, sqlx::Error> {
    for _ in 0..3000 {
        let cancelled: Option<bool> = sqlx::query_scalar(
            "SELECT pg_catalog.pg_cancel_backend($1)
              WHERE pg_catalog.pg_backend_pid() = ANY (pg_catalog.pg_blocking_pids($1))",
        )
        .bind(process)
        .fetch_optional(&mut *blocker)
        .await?;
        if let Some(cancelled) = cancelled {
            return Ok(cancelled);
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    Ok(false)
}

/// The table (quoted, schema-qualified) whose lock `statement` waits for
/// after its first commit; `None` for `VACUUM`, which does not wait.
async fn lock_target(
    connection: &mut PgConnection,
    statement: &OutsideTransaction,
) -> Result<Option<String>, sqlx::Error> {
    let (name, of_index) = match statement {
        OutsideTransaction::CreateIndex { table, .. } => (table, false),
        OutsideTransaction::DropIndex { index } => (index, true),
        OutsideTransaction::Reindex { table, name, .. } => (name, !table),
        OutsideTransaction::DetachPartition { parent, .. } => (parent, false),
        OutsideTransaction::Vacuum => return Ok(None),
    };
    sqlx::query_scalar(
        "SELECT pg_catalog.quote_ident(n.nspname) || '.' || pg_catalog.quote_ident(c.relname)
           FROM pg_catalog.pg_class c
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
          WHERE c.oid = CASE WHEN $2
                             THEN (SELECT i.indrelid FROM pg_catalog.pg_index i
                                    WHERE i.indexrelid = pg_catalog.to_regclass($1))
                             ELSE pg_catalog.to_regclass($1)::oid END",
    )
    .bind(name.sql())
    .bind(of_index)
    .fetch_optional(&mut *connection)
    .await
}

/// `DROP INDEX CONCURRENTLY` of `index` (names quoted).
async fn drop_index_concurrently(connection: &mut PgConnection, index: &ObjectName) -> Result<(), sqlx::Error> {
    let drop = format!("DROP INDEX CONCURRENTLY IF EXISTS {index}");
    sqlx::raw_sql(sqlx::AssertSqlSafe(drop)).execute(connection).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_the_catalog_are_escaped_in_refusals() {
        let name = ObjectName { schema: None, name: "item".to_owned() };
        let refusal = not_owner_refusal(&name, "public.\"t\u{1b}]52\"");
        assert!(refusal.contains("owner of public.\"t\\u{1b}]52\""), "{refusal}");
        let refusal = leftovers_refusal(&[("public".to_owned(), "i\u{7}_ccnew".to_owned())]);
        assert!(!refusal.contains('\u{7}') && refusal.contains("\\u{7}"), "{refusal}");
    }
}
