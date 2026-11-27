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
    batches_committed: AtomicU64,
}

impl MigrationContext {
    pub(crate) fn new(state: DirectionState, mode: ExecutionMode, fault_injector: Option<Arc<FaultInjector>>) -> Self {
        MigrationContext { state, mode, fault_injector, batches_committed: AtomicU64::new(0) }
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
        let record = StateTables::load(connection, self.migration()).await?;
        match record.and_then(|record| record.checkpoint) {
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
        self.state.save_checkpoint(connection, serde_json::to_value(value)?).await?;
        Ok(())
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
