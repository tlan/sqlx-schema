//! PostgreSQL migrations organised as a release tree.
//!
//! # Concepts
//!
//! * A **migration** is a directory of SQL files (`up.pre.sql`, `up.post.sql`,
//!   `down.pre.sql`, ...) plus optional Rust code ([`MigrationCode`]) that runs
//!   between the pre and post files. Each direction runs either in a single
//!   transaction or in phases that are recorded in the database, so a crash
//!   can be resumed or aborted ([`ExecutionMode`]).
//! * A **release** has a parent release and adds migrations. The migrations of a
//!   release are its lineage: the migrations of every release on the path from
//!   the root. Patch branches are siblings in the tree; a backported fix is
//!   linked to its original with [`Satisfies`] so it never runs twice.
//! * The [`Runner`] computes the plan from the migrations a database has applied
//!   to a target release ([`UpgradePlan`]) and runs it in maintenance mode.
//! * The [`verify`] module proves that every possible upgrade gives the same
//!   result as a fresh build, using embedded PostgreSQL or scratch databases
//!   on an existing server.
//!
//! An application embeds its migration directories with
//! [`embed_migrations!`] (releases come from `migrations/releases.toml`),
//! adds its [`MigrationDefinition`]s in a [`CatalogDefinition`], and hands the
//! [`MigrationCatalog`] to [`cli::run_command_line`] or a [`Runner`].
//!
//! The framework supports PostgreSQL 13 and newer ([`MINIMUM_SERVER_MAJOR_VERSION`]).

mod catalog;
pub mod dependencies;
mod error;
mod executor;
mod file_changes;
mod migration;
mod migration_code;
mod plan;
mod release;
mod runner;
pub mod selection;
mod server_version;
pub mod source_check;
mod staging;
mod state;

pub mod cli;
pub mod sql_analysis;
pub mod squash;
pub mod verify;

pub use catalog::{CatalogDefinition, CatalogError, EmbeddedMigrations, MigrationCatalog};
pub use error::Error;
pub use executor::{MigrationExecutor, SqlFileError, run_sql_file};
pub use migration::{
    DeclaredDependency, Direction, DirectionFiles, EmbeddedMigration, ExecutionMode, Migration, MigrationChecksum,
    MigrationCodeFactory, MigrationDefinition, MigrationId, Phase, SqlFile,
};
pub use migration_code::{
    FaultInjector, FaultPoint, MigrationCode, MigrationCodeError, MigrationCodeResult, MigrationContext, SimulatedCrash,
};
pub use plan::{
    AppliedMigrationSet, PlanError, ReachabilityReport, ReleaseMatch, Route, SkippedMigration, StrandedRelease,
    UpgradePlan,
};
pub use release::{DEVELOPMENT_RELEASE, Release, ReleaseDefinition, ReleaseKind, ReleaseName, ReleaseTree, Satisfies};
pub use runner::{
    ChangedMigration, DatabaseStatus, HalfDoneMigration, RUNNER_APPLICATION_NAME, RunOutcome, Runner, RunnerBuilder,
    RunnerOptions,
};
pub use server_version::{MINIMUM_SERVER_MAJOR_VERSION, check_server_version};
pub use state::{DirectionState, EVENT_LOG_TABLE, MigrationEvent, MigrationStateRecord, STATE_TABLE, StateTables};

/// Re-exported so applications use the same versions.
pub use async_trait::async_trait;
pub use sqlx;

/// The on-disk layout of migrations (directories and `releases.toml`).
pub use sqlx_schema_layout as layout;

/// Embed a migrations directory (SQL and `releases.toml`) at compile time;
/// see [`EmbeddedMigrations`].
pub use sqlx_schema_macros::embed_migrations;
