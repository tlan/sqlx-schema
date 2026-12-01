//! PostgreSQL migrations organised as a release tree.
//!
//! # Concepts
//!
//! * A **migration** is a directory of SQL files (`up.pre.sql`, `up.post.sql`,
//!   `down.pre.sql`, ...) plus optional Rust code ([`MigrationCode`]) that runs
//!   between the pre and post files, in its code file `src/migrations/m<id>.rs`
//!   with its [`Execution`]. Each direction runs either in a single
//!   transaction or in phases that are recorded in the database, so a crash
//!   can be resumed or aborted ([`ExecutionMode`]). Its id never changes.
//! * A **release** has a parent release and adds migrations. The migrations of a
//!   release are its lineage: the migrations of every release on the path from
//!   the root. Patch branches are siblings in the tree; a backported fix is
//!   linked to its original with [`Satisfies`] so it never runs twice.
//! * The [`Runner`] computes the plan from the migrations a database has applied
//!   to a target release ([`UpgradePlan`]; by default everything the build
//!   contains) and runs it in maintenance mode. It recognises a database that
//!   ran migrations a squash or a retirement replaced ([`Squashed`]).
//! * [`release_cut`] makes the development migrations a release;
//!   [`release_retire`] folds end-of-life releases into one baseline;
//!   [`squash`] merges development migrations (with code, as [`Steps`]);
//!   [`selection`] builds main-line patches and backports from chosen
//!   migrations.
//! * The [`verify`] module proves that every possible upgrade gives the same
//!   result as a fresh build, on scratch databases on an existing server (or,
//!   in tests, an embedded PostgreSQL).
//!
//! An application defines its catalog with [`catalog!`]: the folders
//! `migrations/rel/<release>/` and `migrations/dev/`, the release tree from
//! `sqlx-schema.toml`, and the Rust code of the migrations that have some
//! (`src/migrations/m<id>.rs`). It hands the
//! [`MigrationCatalog`] to a [`Runner`] (or the ready-made command line,
//! `cli::MigrationCli`, with the default `cli` feature).
//!
//! The framework supports PostgreSQL 13 and newer ([`MINIMUM_SERVER_MAJOR_VERSION`]).

pub mod adoption;
mod catalog;
mod connection;
pub mod dependencies;
mod development_migration;
mod error;
mod executor;
mod file_changes;
pub mod generation;
mod leak;
mod migration;
mod migration_code;
mod plan;
mod proposal_file;
mod release;
pub mod release_cut;
pub mod release_retire;
mod runner;
pub mod schema;
mod schema_check;
pub mod selection;
mod server_version;
pub mod source_check;
mod staging;
mod state;
mod steps;

#[cfg(feature = "cli")]
pub mod cli;
mod sql_analysis;
mod sql_text;
pub mod squash;
pub mod verify;

pub use catalog::{CatalogDefinition, CatalogError, EmbeddedMigrations, EmbeddedSource, MigrationCatalog};
pub use error::{Error, LockHolder};
pub use executor::SqlFileError;
pub use migration::{
    DeclaredDependency, Direction, DirectionFiles, EmbeddedMigration, Execution, ExecutionMode, Migration,
    MigrationChecksum, MigrationCodeFactory, MigrationDefinition, MigrationId, Phase, SqlFile, fingerprint,
    migration_token,
};
pub use migration_code::{
    FaultInjector, FaultPoint, MigrationCode, MigrationCodeError, MigrationCodeResult, MigrationContext, SimulatedCrash,
};
pub use plan::{
    AppliedMigrationSet, DowngradePlan, MigrationPlan, PlanError, ReachabilityReport, ReleaseMatch, Route,
    SkippedMigration, StrandedRelease, UpgradePlan,
};
pub use release::{
    DEVELOPMENT_RELEASE, ExpectedSchema, Release, ReleaseDefinition, ReleaseKind, ReleaseName, ReleaseTree,
    ReleasedChecksum, ReplacedSet, Satisfies, Squashed,
};
pub use runner::{
    ChangedMigration, DatabaseStatus, HalfDoneMigration, Operation, RUNNER_APPLICATION_NAME, RunOutcome, Runner,
    RunnerBuilder, RunnerOptions, StartupPolicy, Warning,
};
pub use schema_check::{SchemaCheck, SchemaCheckMoment, SchemaVerification};
pub use server_version::{MINIMUM_SERVER_MAJOR_VERSION, check_server_version};
pub use state::{EVENT_LOG_TABLE, MigrationEvent, MigrationStateRecord, STATE_TABLE, StateTables};
pub use steps::{Step, Steps};

/// Re-exported so applications use the same versions.
pub use async_trait::async_trait;
pub use sqlx;

/// The on-disk layout of migrations (folders and the settings file).
pub use sqlx_schema_layout as layout;

/// Embed a migration set (the settings file and every migration's SQL) at
/// compile time; see [`EmbeddedMigrations`].
pub use sqlx_schema_macros::embed_migrations;

/// Define the crate's migration catalog: the embedded migration set and each
/// migration's code file `src/migrations/m<id>.rs` (its `EXECUTION`, see
/// [`Execution`]), as `EMBEDDED_MIGRATIONS`, `MIGRATION_DEFINITIONS`,
/// `CATALOG_DEFINITION` and `catalog()`.
pub use sqlx_schema_macros::catalog;
