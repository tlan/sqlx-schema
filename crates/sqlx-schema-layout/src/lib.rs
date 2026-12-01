//! The on-disk layout of `sqlx-schema` migrations, shared by the macros
//! `catalog!` and `embed_migrations!` (at compile time), the runtime (release
//! cuts, squash and release proposals, retirement) and the `sqlx-schema`
//! command (scaffolding). Applications use it through `sqlx-schema`.
//!
//! ```text
//! <crate>/
//!   sqlx-schema.toml        the settings and release tree (see [`settings`])
//!   migrations/
//!     rel/R2/               the migrations of release R2 (see [`tree`])
//!       schema.json         its expected schema (`schema.yaml`; `schema.sql` for review)
//!       0004_split_name/    one directory per migration (see [`files`])
//!         up.pre.sql
//!         up.post.sql
//!         down.pre.sql
//!     dev/                  the development migrations
//!     proposals/R4/         squash and release proposals under review, not migrations
//!   src/migrations/m0004_split_name.rs   a migration's Rust code (see `sqlx_schema::catalog!`)
//! ```
//!
//! Migration ids follow the set's [`naming`] scheme. [`scaffold`] creates
//! sets and migrations, and reads the project file `.sqlx-schema.toml` that
//! lists a project's sets.

pub mod code;
pub mod files;
pub mod naming;
mod problems;
pub mod scaffold;
pub mod settings;
pub mod tree;

pub use files::{
    LoadedDirectionFiles, LoadedMigration, LoadedSqlFile, MigrationDirectory, ScanError, is_valid_migration_id,
    scan_migration_directory_at,
};
pub use naming::{NamingScheme, description_of};
pub use problems::Problems;
pub use settings::{
    ChecksumEntry, CopyEntry, DeclaredDependency, MigrationDependencies, NewRelease, RecordKind, ReleaseSettings,
    ReplacedMigrations, SatisfiesEntry, SchemaFileFormat, SchemaSettings, Settings, SettingsEditor, SettingsError,
    SquashRecord, is_valid_checksum, migration_token, release_name_problem,
};
/// For `sqlx-schema`'s own reading and writing of the layout's TOML files
/// (proposals) with the same parser; not part of this crate's API (its
/// version follows `toml_edit`'s, not this crate's).
#[doc(hidden)]
pub use toml_edit;
pub use tree::{
    EXPECTED_SCHEMA_FILE_STEM, ExpectedSchemaFiles, MigrationFolder, MigrationTree, MigrationsLayout, ReleaseFolder,
    TreeError,
};

/// SQL text as it is compared and checksummed: without a leading UTF-8 byte
/// order mark (some Windows editors write one) and with CRLF line endings as
/// LF, so neither an editor nor a checkout makes a migration look changed.
pub fn normalized_sql(sql: &str) -> String {
    sql.strip_prefix('\u{feff}').unwrap_or(sql).replace("\r\n", "\n")
}

/// Name of the folder inside the migrations folder that holds squash and
/// release proposals under review (`proposals/<release>/`).
pub const PROPOSALS_DIRECTORY: &str = "proposals";
