//! Application callbacks used by verification: seed data, invariants,
//! seal verification, and which tables are sealed with `xmin`.

use sqlx::PgConnection;

use crate::migration::MigrationId;
use crate::migration_code::MigrationCodeResult;
use crate::plan::{AppliedMigrationSet, ReleaseMatch};
use crate::release::ReleaseName;

/// Describes the database a hook runs against.
#[derive(Clone, Debug)]
pub struct DatabaseState {
    /// The migrations applied to the database.
    pub applied: AppliedMigrationSet,
    /// The release those migrations amount to.
    pub release: ReleaseMatch,
}

impl DatabaseState {
    /// True when exactly this migration has been applied. A migration made
    /// unnecessary by another (see [`Satisfies`](crate::Satisfies)) does not
    /// count, so check both ids where it matters, e.g.
    /// `has_migration("r1p3_fix") || has_migration("r2p1_fix")`.
    pub fn has_migration(&self, migration_id: &str) -> bool {
        self.applied.known_migrations().any(|migration: MigrationId| migration.as_str() == migration_id)
    }

    /// True when the database is exactly at `release`.
    pub fn is_release(&self, release: &str) -> bool {
        matches!(self.release, ReleaseMatch::Exactly(name) if name.as_str() == release)
    }
}

/// Callbacks an application provides so verification can exercise its data.
/// Every method has a default that does nothing.
#[crate::async_trait]
pub trait VerificationHooks: Send + Sync {
    /// Insert representative data. Called while building `release` from
    /// scratch, right after the release's own migrations have been applied.
    /// Seed once at the root; later releases only add data for what they
    /// introduce, and the migrations carry earlier data forward.
    async fn seed(&self, _connection: &mut PgConnection, _release: ReleaseName) -> MigrationCodeResult {
        Ok(())
    }

    /// Check data invariants. Return an error describing the first violation.
    async fn check_invariants(&self, _connection: &mut PgConnection, _state: &DatabaseState) -> MigrationCodeResult {
        Ok(())
    }

    /// Verify the tamper seals of every sealed row.
    async fn verify_seals(&self, _connection: &mut PgConnection, _state: &DatabaseState) -> MigrationCodeResult {
        Ok(())
    }

    /// Tables whose rows are sealed with `xmin`. Verification fails when a
    /// migration writes new row versions in one of them without declaring it in
    /// `MigrationDefinition::tables_receiving_new_xmin`.
    fn sealed_tables(&self) -> &'static [&'static str] {
        &[]
    }

    /// `(table, column)` pairs left out of data comparison, e.g. values
    /// generated during the migration such as timestamps.
    fn columns_excluded_from_data_comparison(&self) -> &'static [(&'static str, &'static str)] {
        &[]
    }
}

/// Hooks that do nothing: schema-only verification.
#[derive(Debug)]
pub struct NoVerificationHooks;

impl VerificationHooks for NoVerificationHooks {}
