//! The on-disk layout of `sqlx-schema` migrations, shared by the
//! `embed_migrations!` macro (at compile time) and the runtime (squash
//! proposals). Applications use it through `sqlx-schema`.
//!
//! ```text
//! migrations/
//!   releases.toml           the release tree and satisfies links (see [`releases`])
//!   r2_0001_split_name/     one directory per migration (see [`files`])
//!     migration.toml        optional: declared dependencies (see [`manifest`])
//!     up.pre.sql
//!     up.post.sql
//!     down.pre.sql
//!   proposals/R4/           squash proposals under review, not migrations
//! ```

pub mod files;
pub mod manifest;
mod problems;
pub mod releases;

pub use files::{
    LoadedDirectionFiles, LoadedMigration, LoadedSqlFile, MigrationDirectory, ScanError, is_valid_migration_id,
    scan_migration_directory_at, scan_migrations_directory,
};
pub use manifest::{DeclaredDependency, MigrationManifest, MigrationManifestError};
pub use problems::Problems;
pub use releases::{
    DevelopmentEntry, NewRelease, ReleaseEntry, ReleasesFile, ReleasesFileError, SatisfiesEntry, cut_release,
};
/// Re-exported for reading and writing other TOML files of the layout (e.g.
/// squash proposals) with the same parser.
pub use toml_edit;

/// SQL text as it is compared and checksummed: without a leading UTF-8 byte
/// order mark (some Windows editors write one) and with CRLF line endings as
/// LF, so neither an editor nor a checkout makes a migration look changed.
pub fn normalized_sql(sql: &str) -> String {
    sql.strip_prefix('\u{feff}').unwrap_or(sql).replace("\r\n", "\n")
}

/// Name of the release tree file inside the migrations directory.
pub const RELEASES_FILE: &str = "releases.toml";

/// Name of the optional per-migration file with facts the SQL does not show,
/// such as declared dependencies (see [`manifest`]).
pub const MIGRATION_FILE: &str = "migration.toml";

/// Name of the directory inside the migrations directory that holds squash
/// proposals under review (`proposals/<release>/`).
pub const PROPOSALS_DIRECTORY: &str = "proposals";
