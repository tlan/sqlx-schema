//! The code of a migration merged by `squash` from migrations with code: the
//! originals' code and the SQL between them, run as steps in order.
//!
//! A merged migration's `up.pre.sql` holds the SQL before its first code
//! step and `up.post.sql` the SQL after its last; [`Steps`] runs what lies
//! between. In a single transaction the steps run in it. Phased, each SQL
//! step commits in a transaction of its own, each code step runs as its
//! original did (its own batches), and the checkpoint records the step
//! reached and that step's own checkpoint, so a resume continues inside the
//! step where it stopped.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use sqlx::{Connection, PgConnection};

use crate::migration::{Direction, MigrationCodeFactory, MigrationId, SqlFile};
use crate::migration_code::{MigrationCode, MigrationCodeResult, MigrationContext};

/// One step of merged code.
#[derive(Clone, Copy, Debug)]
pub enum Step {
    /// SQL between two code steps (several statements allowed).
    Sql(&'static str),
    /// An original migration's code (its `EXECUTION.code`; `None` does nothing).
    Code(Option<MigrationCodeFactory>),
}

/// The code of a merged migration: its steps in each direction.
#[derive(Clone, Copy, Debug)]
pub struct Steps {
    up: &'static [Step],
    down: &'static [Step],
}

impl Steps {
    /// Run `up` in the up direction and `down` in the down direction.
    pub const fn new(up: &'static [Step], down: &'static [Step]) -> Self {
        Steps { up, down }
    }

    async fn run(
        &self,
        steps: &[Step],
        direction: Direction,
        connection: &mut PgConnection,
        context: &MigrationContext,
    ) -> MigrationCodeResult {
        let single_transaction = context.runs_in_single_transaction();
        let start = if single_transaction { 0 } else { context.saved_step(connection).await? };
        for (index, step) in steps.iter().enumerate().skip(start) {
            match step {
                Step::Sql(sql) if single_transaction => {
                    crate::executor::run_sql_file(connection, &SqlFile { file_name: "merged step", sql }).await?;
                }
                Step::Sql(sql) => {
                    let mut transaction = connection.begin().await?;
                    crate::executor::run_sql_file(&mut transaction, &SqlFile { file_name: "merged step", sql }).await?;
                    // Recorded by the session's own role, whatever the SQL set.
                    crate::executor::reset_session(&mut transaction).await?;
                    context.save_step(&mut transaction, index + 1).await?;
                    transaction.commit().await?;
                    context.batch_committed().await?;
                }
                Step::Code(factory) => {
                    // As the original's code ran: with the session's own role
                    // and search_path, whatever the SQL step before set.
                    crate::executor::reset_session(connection).await?;
                    if let Some(factory) = factory {
                        let code = factory();
                        let step_context = context.for_step(index);
                        match direction {
                            Direction::Up => code.up(connection, &step_context).await?,
                            Direction::Down => code.down(connection, &step_context).await?,
                        }
                    }
                    if !single_transaction {
                        let mut transaction = connection.begin().await?;
                        crate::executor::reset_session(&mut transaction).await?;
                        context.save_step(&mut transaction, index + 1).await?;
                        transaction.commit().await?;
                    }
                }
            }
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl MigrationCode for Steps {
    async fn up(&self, connection: &mut PgConnection, context: &MigrationContext) -> MigrationCodeResult {
        self.run(self.up, Direction::Up, connection, context).await
    }

    async fn down(&self, connection: &mut PgConnection, context: &MigrationContext) -> MigrationCodeResult {
        self.run(self.down, Direction::Down, connection, context).await
    }

    fn merged_steps(&self) -> Option<Steps> {
        Some(*self)
    }
}

/// How deep merged code may nest (a squash of a squash's result nests one
/// level per squash); deeper is taken for code that contains itself.
const MAXIMUM_NESTING: usize = 64;

/// The SQL of the merged steps of `code` in `direction`, in the order it
/// runs, one text per SQL step, from merged code nested in its steps too;
/// empty for code that is not merged (it has no SQL of its own).
pub(crate) fn merged_sql(
    code: Option<MigrationCodeFactory>,
    direction: Direction,
) -> Result<Vec<&'static str>, String> {
    fn collect(
        code: Option<MigrationCodeFactory>,
        direction: Direction,
        depth: usize,
        sql: &mut Vec<&'static str>,
    ) -> Result<(), String> {
        let Some(steps) = code.and_then(|factory| factory().merged_steps()) else { return Ok(()) };
        if depth >= MAXIMUM_NESTING {
            return Err(format!("its merged code nests more than {MAXIMUM_NESTING} levels deep"));
        }
        let steps = match direction {
            Direction::Up => steps.up,
            Direction::Down => steps.down,
        };
        for step in steps {
            match step {
                Step::Sql(text) => sql.push(text),
                Step::Code(inner) => collect(*inner, direction, depth + 1, sql)?,
            }
        }
        Ok(())
    }
    let mut sql = Vec::new();
    collect(code, direction, 0, &mut sql)?;
    Ok(sql)
}

/// Steps built at run time (a squash proposal being verified), by migration:
/// a [`MigrationCodeFactory`] is a plain function, so the code it makes looks
/// its steps up by the migration it runs for.
fn registry() -> &'static Mutex<HashMap<MigrationId, Steps>> {
    static REGISTRY: OnceLock<Mutex<HashMap<MigrationId, Steps>>> = OnceLock::new();
    REGISTRY.get_or_init(Mutex::default)
}

/// Make `steps` the code of `migration` for [`registered_steps`].
pub(crate) fn register(migration: MigrationId, steps: Steps) {
    registry().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(migration, steps);
}

/// The factory of code that runs the steps registered for its migration.
pub(crate) fn registered_steps() -> Box<dyn MigrationCode> {
    Box::new(RegisteredSteps)
}

struct RegisteredSteps;

impl RegisteredSteps {
    fn steps(context: &MigrationContext) -> MigrationCodeResult<Steps> {
        let steps =
            registry().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&context.migration()).copied();
        steps.ok_or_else(|| format!("no merged code is registered for {}", context.migration()).into())
    }
}

#[async_trait::async_trait]
impl MigrationCode for RegisteredSteps {
    async fn up(&self, connection: &mut PgConnection, context: &MigrationContext) -> MigrationCodeResult {
        Self::steps(context)?.up(connection, context).await
    }

    async fn down(&self, connection: &mut PgConnection, context: &MigrationContext) -> MigrationCodeResult {
        Self::steps(context)?.down(connection, context).await
    }
}
