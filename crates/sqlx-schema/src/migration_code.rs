//! The Rust part of a migration, the context it runs with, and fault injection
//! used by verification to simulate crashes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::PgConnection;

use crate::migration::{Direction, ExecutionMode, MigrationId};
use crate::state::{DirectionState, StateTables};

/// Error type for migration code. Any error converts into it with `?`.
pub type MigrationCodeError = Box<dyn std::error::Error + Send + Sync>;

/// Result type for migration code.
pub type MigrationCodeResult<T = ()> = Result<T, MigrationCodeError>;

/// The Rust part of a migration. It runs after the pre files and before the post
/// files of a direction.
///
/// In [`ExecutionMode::SingleTransaction`] the connection is inside the
/// migration's transaction: do not commit.
///
/// In [`ExecutionMode::Phased`] the code owns its transactions. Open them
/// with `connection.begin()` on the connection you are given (a top-level
/// transaction, never a savepoint), commit work in batches, and:
/// - if the direction is resumable, save a checkpoint in each batch's
///   transaction ([`MigrationContext::save_checkpoint`]) or make the code
///   idempotent;
/// - call [`MigrationContext::batch_committed`] after each commit, so
///   verification can simulate a crash there.
///
/// Rows written inside a savepoint get the savepoint's transaction id as
/// `xmin`, not the top-level one. If you seal rows with `xmin`, write the
/// data and the seal at the same transaction level and take the `xmin`
/// from the row (`UPDATE ... RETURNING xmin`).
#[async_trait::async_trait]
pub trait MigrationCode: Send + Sync {
    /// Runs in the up direction.
    async fn up(&self, _connection: &mut PgConnection, _context: &MigrationContext) -> MigrationCodeResult {
        Ok(())
    }

    /// Runs in the down direction.
    async fn down(&self, _connection: &mut PgConnection, _context: &MigrationContext) -> MigrationCodeResult {
        Ok(())
    }

    /// Undoes the work of a half-done direction (`context.direction()`),
    /// before that direction's `abort.sql` runs. Use it for undo work too
    /// large for one transaction, e.g. restoring rows from an undo table in
    /// batches. It may be interrupted and run again, so it must be
    /// idempotent: delete undo rows in the same transaction that restores
    /// them.
    async fn abort(&self, _connection: &mut PgConnection, _context: &MigrationContext) -> MigrationCodeResult {
        Ok(())
    }
}

/// Where a simulated crash happens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FaultPoint {
    /// Right after the pre phase committed.
    AfterPrePhase,
    /// Right after the code reported this many committed batches (1-based).
    AfterBatch(u64),
    /// After the code returned, before the code phase is recorded.
    AfterCodePhase,
}

/// Simulates crashes and slow execution of one migration direction. Used by
/// verification and tests; production runs have none.
#[derive(Debug)]
pub struct FaultInjector {
    migration: MigrationId,
    direction: Direction,
    fail_at: Option<FaultPoint>,
    delay_after_each_batch: Option<Duration>,
    triggered: AtomicBool,
}

/// Error returned when a simulated crash is triggered.
#[derive(Debug, thiserror::Error)]
#[error("simulated crash in {migration} {direction} at {point:?}")]
pub struct SimulatedCrash {
    /// The migration that crashed.
    pub migration: MigrationId,
    /// The direction that was running (or being aborted).
    pub direction: Direction,
    /// Where it crashed.
    pub point: FaultPoint,
}

impl FaultInjector {
    /// Fail once at `point` while `migration` runs in `direction`.
    pub fn fail_at(migration: MigrationId, direction: Direction, point: FaultPoint) -> Self {
        FaultInjector {
            migration,
            direction,
            fail_at: Some(point),
            delay_after_each_batch: None,
            triggered: AtomicBool::new(false),
        }
    }

    /// Sleep after each committed batch of `migration` in `direction`, to give a
    /// test time to kill the run.
    pub fn delay_batches(migration: MigrationId, direction: Direction, delay: Duration) -> Self {
        FaultInjector {
            migration,
            direction,
            fail_at: None,
            delay_after_each_batch: Some(delay),
            triggered: AtomicBool::new(false),
        }
    }

    /// True once the simulated crash has happened.
    pub fn has_triggered(&self) -> bool {
        self.triggered.load(Ordering::SeqCst)
    }

    fn applies_to(&self, migration: MigrationId, direction: Direction) -> bool {
        self.migration == migration && self.direction == direction
    }

    /// Fail if `point` is the configured crash point (only once).
    pub(crate) fn check(&self, migration: MigrationId, direction: Direction, point: FaultPoint) -> MigrationCodeResult {
        if self.applies_to(migration, direction)
            && self.fail_at == Some(point)
            && !self.triggered.swap(true, Ordering::SeqCst)
        {
            return Err(Box::new(SimulatedCrash { migration, direction, point }));
        }
        Ok(())
    }

    async fn after_batch(
        &self,
        migration: MigrationId,
        direction: Direction,
        batch_number: u64,
    ) -> MigrationCodeResult {
        if !self.applies_to(migration, direction) {
            return Ok(());
        }
        if let Some(delay) = self.delay_after_each_batch {
            tokio::time::sleep(delay).await;
        }
        self.check(migration, direction, FaultPoint::AfterBatch(batch_number))
    }
}

/// Handed to migration code: identifies the migration and direction, gives access to
/// the checkpoint, and reports committed batches.
#[derive(Debug)]
pub struct MigrationContext {
    state: DirectionState,
    mode: ExecutionMode,
    fault_injector: Option<Arc<FaultInjector>>,
    batches_committed: Arc<AtomicU64>,
    /// The steps of merged code this context is for, outermost first (a
    /// merged migration squashed again nests): its checkpoints are kept as
    /// `{"step": n, "checkpoint": ...}`, one level per step.
    steps: Vec<usize>,
}

/// The checkpoint of merged code ([`crate::Steps`]): the step it reached
/// and that step's own checkpoint.
#[derive(serde::Serialize, serde::Deserialize)]
struct StepCheckpoint {
    step: usize,
    checkpoint: Option<serde_json::Value>,
}

/// `value` as stored for the scope `steps` (outermost first).
fn wrap_steps(steps: &[usize], value: serde_json::Value) -> MigrationCodeResult<serde_json::Value> {
    let mut value = value;
    for step in steps.iter().rev() {
        value = serde_json::to_value(StepCheckpoint { step: *step, checkpoint: Some(value) })?;
    }
    Ok(value)
}

/// The checkpoint of scope `steps` in `stored`, or `None` when it holds
/// another step's.
fn unwrap_steps(steps: &[usize], stored: serde_json::Value) -> MigrationCodeResult<Option<serde_json::Value>> {
    let mut value = stored;
    for step in steps {
        match serde_json::from_value::<StepCheckpoint>(value)? {
            StepCheckpoint { step: saved, checkpoint: Some(inner) } if saved == *step => value = inner,
            _ => return Ok(None),
        }
    }
    Ok(Some(value))
}

impl MigrationContext {
    pub(crate) fn new(state: DirectionState, mode: ExecutionMode, fault_injector: Option<Arc<FaultInjector>>) -> Self {
        MigrationContext {
            state,
            mode,
            fault_injector,
            batches_committed: Arc::new(AtomicU64::new(0)),
            steps: Vec::new(),
        }
    }

    /// The context for step `step` of merged code: the same migration, with
    /// checkpoints scoped to the step (within this context's own scope).
    pub(crate) fn for_step(&self, step: usize) -> MigrationContext {
        let mut steps = self.steps.clone();
        steps.push(step);
        MigrationContext {
            state: self.state,
            mode: self.mode,
            fault_injector: self.fault_injector.clone(),
            batches_committed: self.batches_committed.clone(),
            steps,
        }
    }

    /// The checkpoint stored for this context's scope: the migration's
    /// checkpoint, unwrapped one level per step while the steps match.
    async fn scoped_checkpoint(&self, connection: &mut PgConnection) -> MigrationCodeResult<Option<serde_json::Value>> {
        let record = StateTables::load(connection, self.migration()).await?;
        match record.and_then(|record| record.checkpoint) {
            Some(value) => unwrap_steps(&self.steps, value),
            None => Ok(None),
        }
    }

    /// Store `value` as this context's checkpoint, wrapped one level per step.
    async fn save_scoped(&self, connection: &mut PgConnection, value: serde_json::Value) -> MigrationCodeResult {
        self.state.save_checkpoint(connection, wrap_steps(&self.steps, value)?).await?;
        Ok(())
    }

    /// The step merged code reached in an earlier, interrupted run (0 when
    /// none).
    pub(crate) async fn saved_step(&self, connection: &mut PgConnection) -> MigrationCodeResult<usize> {
        match self.scoped_checkpoint(connection).await? {
            Some(value) => Ok(serde_json::from_value::<StepCheckpoint>(value)?.step),
            None => Ok(0),
        }
    }

    /// Record that merged code reached step `step` (in the caller's transaction).
    pub(crate) async fn save_step(&self, connection: &mut PgConnection, step: usize) -> MigrationCodeResult {
        self.save_scoped(connection, serde_json::to_value(StepCheckpoint { step, checkpoint: None })?).await
    }

    /// The migration whose code is running.
    pub fn migration(&self) -> MigrationId {
        self.state.migration()
    }

    /// The direction being run, or being aborted inside `MigrationCode::abort`.
    pub fn direction(&self) -> Direction {
        self.state.direction()
    }

    /// True when the code runs inside the migration's single transaction and
    /// must not commit.
    pub fn runs_in_single_transaction(&self) -> bool {
        self.mode == ExecutionMode::SingleTransaction
    }

    /// The checkpoint saved by an earlier, interrupted run of this direction.
    pub async fn load_checkpoint<T: DeserializeOwned>(
        &self,
        connection: &mut PgConnection,
    ) -> MigrationCodeResult<Option<T>> {
        match self.scoped_checkpoint(connection).await? {
            Some(value) => Ok(Some(serde_json::from_value(value)?)),
            None => Ok(None),
        }
    }

    /// Save a checkpoint. Call it inside the transaction of the batch it
    /// describes, so the batch and the checkpoint commit together.
    pub async fn save_checkpoint<T: Serialize + Sync>(
        &self,
        connection: &mut PgConnection,
        value: &T,
    ) -> MigrationCodeResult {
        self.save_scoped(connection, serde_json::to_value(value)?).await
    }

    /// Report that a batch committed. Returns an error when verification
    /// simulates a crash at this batch; pass it on with `?`.
    pub async fn batch_committed(&self) -> MigrationCodeResult {
        let batch_number = self.batches_committed.fetch_add(1, Ordering::SeqCst) + 1;
        match &self.fault_injector {
            Some(injector) => injector.after_batch(self.migration(), self.direction(), batch_number).await,
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn checkpoints_of_nested_steps_keep_every_level() {
        // Merged code squashed again: step 1 of the outer code is merged
        // code too, which is in its step 2, whose own code saved a checkpoint.
        let stored = wrap_steps(&[1, 2], json!({"row": 7})).unwrap();
        assert_eq!(stored, json!({"step": 1, "checkpoint": {"step": 2, "checkpoint": {"row": 7}}}));
        assert_eq!(unwrap_steps(&[1, 2], stored.clone()).unwrap(), Some(json!({"row": 7})));
        // The outer steps see where the inner merged code is, not its code's checkpoint.
        assert_eq!(unwrap_steps(&[1], stored.clone()).unwrap(), Some(json!({"step": 2, "checkpoint": {"row": 7}})));
        assert_eq!(unwrap_steps(&[1, 3], stored.clone()).unwrap(), None, "another inner step's checkpoint");
        assert_eq!(unwrap_steps(&[0], stored.clone()).unwrap(), None, "another outer step's checkpoint");
        assert_eq!(unwrap_steps(&[], stored.clone()).unwrap(), Some(stored));
    }
}
