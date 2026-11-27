//! Migrations: the SQL files embedded at build time, the per-migration
//! configuration, and the resolved [`Migration`] the framework executes.

use std::fmt;

use sha2::{Digest, Sha256};

use crate::migration_code::MigrationCode;
use crate::release::ReleaseName;

/// Stable identifier of a migration: its directory name, e.g. `r2_0001_split_name`.
///
/// Stored in the state table, so it must never change once a migration has
/// shipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MigrationId(&'static str);

impl MigrationId {
    /// Wrap an id without checking it; the catalog validates ids when built.
    pub const fn new(id: &'static str) -> Self {
        MigrationId(id)
    }

    /// The id as stored in the state table.
    pub const fn as_str(self) -> &'static str {
        self.0
    }

    /// Migration ids become directory names, database values and Rust string
    /// literals, so they are restricted to lowercase letters, digits and `_`.
    /// `embed_migrations!` applies the same rule at compile time.
    pub fn is_valid(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= 100
            && id
                .chars()
                .all(|character| character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_')
    }
}

impl fmt::Display for MigrationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

/// Apply (up) or revert (down).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    /// Apply the migration.
    Up,
    /// Revert the migration.
    Down,
}

impl Direction {
    /// The value stored in the state tables: `up` or `down`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Direction::Up => "up",
            Direction::Down => "down",
        }
    }

    /// Down for up and up for down; an abort ends in the opposite direction.
    pub const fn opposite(self) -> Direction {
        match self {
            Direction::Up => Direction::Down,
            Direction::Down => Direction::Up,
        }
    }

    /// Parse a value written by [`Direction::as_str`].
    pub fn parse(text: &str) -> Option<Direction> {
        match text {
            "up" => Some(Direction::Up),
            "down" => Some(Direction::Down),
            _ => None,
        }
    }
}

impl fmt::Display for Direction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The last phase of a direction that committed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
    /// The pre files committed; the code has not finished.
    PreDone,
    /// The code finished; the post files have not committed.
    CodeDone,
    /// The direction is complete.
    PostDone,
    /// An abort started. From here only abort may continue, because the
    /// abort code may already have undone part of the work.
    Aborting,
}

impl Phase {
    /// The value stored in `migration_state.phase`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Phase::PreDone => "pre_done",
            Phase::CodeDone => "code_done",
            Phase::PostDone => "post_done",
            Phase::Aborting => "aborting",
        }
    }

    /// Parse a value written by [`Phase::as_str`].
    pub fn parse(text: &str) -> Option<Phase> {
        match text {
            "pre_done" => Some(Phase::PreDone),
            "code_done" => Some(Phase::CodeDone),
            "post_done" => Some(Phase::PostDone),
            "aborting" => Some(Phase::Aborting),
            _ => None,
        }
    }

    /// True for the phases that mean "started but not finished".
    pub const fn is_partial(self) -> bool {
        matches!(self, Phase::PreDone | Phase::CodeDone | Phase::Aborting)
    }
}

impl fmt::Display for Phase {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// How one direction of a migration runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionMode {
    /// Pre files, code and post files in one transaction. A failure rolls
    /// everything back, so there is never anything to resume or abort.
    SingleTransaction,
    /// Pre files in one transaction, then the code with its own
    /// transactions, then post files in one transaction. Each phase is
    /// recorded in the state table in the same transaction as its work.
    Phased {
        /// A crash can be resumed: the code saves checkpoints or is idempotent.
        resumable: bool,
        /// A half-done direction can be undone, by the code's `abort` and/or
        /// the direction's `abort.sql`.
        abortable: bool,
    },
}

impl ExecutionMode {
    /// Phased and resumable: a half-done run can continue from its checkpoint.
    pub const fn is_resumable(self) -> bool {
        matches!(self, ExecutionMode::Phased { resumable: true, .. })
    }

    /// Phased and abortable: a half-done run can be undone.
    pub const fn is_abortable(self) -> bool {
        matches!(self, ExecutionMode::Phased { abortable: true, .. })
    }
}

/// One SQL file of a migration, embedded at build time.
#[derive(Clone, Copy, Debug)]
pub struct SqlFile {
    /// The file's name inside the migration directory, e.g. `up.pre.2.sql`.
    pub file_name: &'static str,
    /// The file's contents; may hold several statements.
    pub sql: &'static str,
}

/// The SQL files of one direction of a migration.
#[derive(Clone, Copy, Debug)]
pub struct DirectionFiles {
    /// Run in order, all in one transaction.
    pub pre: &'static [SqlFile],
    /// Run in order, all in one transaction.
    pub post: &'static [SqlFile],
    /// Undoes `pre` when a half-done direction is aborted.
    pub abort: Option<SqlFile>,
}

impl DirectionFiles {
    /// A direction without files.
    pub const EMPTY: DirectionFiles = DirectionFiles { pre: &[], post: &[], abort: None };

    /// True when the direction has no pre or post files.
    pub fn has_no_work_files(&self) -> bool {
        self.pre.is_empty() && self.post.is_empty()
    }

    fn all_files(&self) -> impl Iterator<Item = &SqlFile> {
        self.pre.iter().chain(self.post.iter()).chain(self.abort.iter())
    }
}

/// A dependency declared in a migration's `migration.toml`: `migration`
/// must run before the one declaring it, for a reason the SQL does not show
/// (typically the migration's Rust code).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeclaredDependency {
    /// The migration that must run first.
    pub migration: &'static str,
    /// Why, for reviewers and release selection.
    pub reason: &'static str,
}

/// A migration directory as embedded by `embed_migrations!`.
#[derive(Clone, Copy, Debug)]
pub struct EmbeddedMigration {
    /// The directory name, which is the migration id.
    pub id: &'static str,
    /// Files of the up direction.
    pub up: DirectionFiles,
    /// Files of the down direction (empty when the migration is irreversible).
    pub down: DirectionFiles,
    /// Dependencies declared in its `migration.toml`. Not part of the
    /// checksum: adding a forgotten dependency to a released migration
    /// changes no SQL.
    pub depends_on: &'static [DeclaredDependency],
    /// The migration this one is a backport copy of (`copy_of` in its
    /// `migration.toml`). Without a definition of its own it runs with the
    /// original's.
    pub copy_of: Option<&'static str>,
}

impl EmbeddedMigration {
    /// The files of `direction`.
    pub fn files(&self, direction: Direction) -> &DirectionFiles {
        match direction {
            Direction::Up => &self.up,
            Direction::Down => &self.down,
        }
    }
}

/// Creates the Rust code of a migration. A plain function pointer keeps
/// definitions `const`.
pub type MigrationCodeFactory = fn() -> Box<dyn MigrationCode>;

/// Configuration of a migration. Migrations without a definition use
/// [`MigrationDefinition::defaults`]: single transaction both ways, no code.
#[derive(Clone, Copy)]
pub struct MigrationDefinition {
    /// The migration directory this configures.
    pub id: &'static str,
    /// How the up direction runs.
    pub up: ExecutionMode,
    /// How the down direction runs.
    pub down: ExecutionMode,
    /// The migration's Rust code, run between the pre and post files.
    pub code: Option<MigrationCodeFactory>,
    /// Tables in which this migration writes new row versions, which gives those
    /// rows a new `xmin`. Rows sealed with `xmin` must be re-sealed by the
    /// migration, and verification fails if a sealed table gets new row versions
    /// without being listed here.
    pub tables_receiving_new_xmin: &'static [&'static str],
}

impl MigrationDefinition {
    /// Defaults for `id`: single transaction both ways, no code.
    pub const fn defaults(id: &'static str) -> Self {
        MigrationDefinition {
            id,
            up: ExecutionMode::SingleTransaction,
            down: ExecutionMode::SingleTransaction,
            code: None,
            tables_receiving_new_xmin: &[],
        }
    }

    /// The execution mode of `direction`.
    pub fn mode(&self, direction: Direction) -> ExecutionMode {
        match direction {
            Direction::Up => self.up,
            Direction::Down => self.down,
        }
    }
}

impl fmt::Debug for MigrationDefinition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MigrationDefinition")
            .field("id", &self.id)
            .field("up", &self.up)
            .field("down", &self.down)
            .field("has_code", &self.code.is_some())
            .field("tables_receiving_new_xmin", &self.tables_receiving_new_xmin)
            .finish()
    }
}

/// SHA-256 over a migration's SQL files and how it runs (the execution mode
/// of each direction, and whether it has Rust code), stored when the
/// migration is applied so later changes to a shipped migration are
/// detected: a released migration changed from phased to single-transaction
/// while a database is half-done in it would otherwise resume the wrong way.
/// Declared dependencies and `tables_receiving_new_xmin` are not included:
/// they describe the migration, they do not change what it does.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct MigrationChecksum(pub [u8; 32]);

impl MigrationChecksum {
    /// The checksum of every file of both directions (names, and contents as
    /// [`normalized_sql`](sqlx_schema_layout::normalized_sql) gives them) and
    /// of how `definition` runs them.
    pub fn of(files: &EmbeddedMigration, definition: &MigrationDefinition) -> Self {
        let mut hasher = Sha256::new();
        for direction in [Direction::Up, Direction::Down] {
            let mode = match definition.mode(direction) {
                ExecutionMode::SingleTransaction => "single-transaction".to_owned(),
                ExecutionMode::Phased { resumable, abortable } => {
                    format!("phased resumable={resumable} abortable={abortable}")
                }
            };
            hasher.update((mode.len() as u64).to_le_bytes());
            hasher.update(mode.as_bytes());
        }
        hasher.update([u8::from(definition.code.is_some())]);
        for direction in [Direction::Up, Direction::Down] {
            for file in files.files(direction).all_files() {
                // Lengths make the encoding unambiguous.
                hasher.update(direction.as_str().as_bytes());
                hasher.update((file.file_name.len() as u64).to_le_bytes());
                hasher.update(file.file_name.as_bytes());
                let sql = sqlx_schema_layout::normalized_sql(file.sql);
                hasher.update((sql.len() as u64).to_le_bytes());
                hasher.update(sql.as_bytes());
            }
        }
        MigrationChecksum(hasher.finalize().into())
    }

    /// The 32 bytes as stored in `migration_state.checksum`.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for MigrationChecksum {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in &self.0[..6] {
            write!(formatter, "{byte:02x}")?;
        }
        formatter.write_str("…")
    }
}

/// A migration as the framework executes it: files, configuration, checksum and
/// the release it belongs to. Cheap to copy.
#[derive(Clone, Copy, Debug)]
pub struct Migration {
    /// The migration's id.
    pub id: MigrationId,
    /// The release that adds it.
    pub release: ReleaseName,
    /// Its embedded SQL files.
    pub files: &'static EmbeddedMigration,
    /// Its configuration ([`MigrationDefinition::defaults`] when none was given).
    pub definition: MigrationDefinition,
    /// The checksum of `files`.
    pub checksum: MigrationChecksum,
}

impl Migration {
    /// Combine files, configuration and release; computes the checksum.
    pub fn new(files: &'static EmbeddedMigration, definition: MigrationDefinition, release: ReleaseName) -> Self {
        Migration {
            id: MigrationId::new(files.id),
            release,
            files,
            definition,
            checksum: MigrationChecksum::of(files, &definition),
        }
    }

    /// The execution mode of `direction`.
    pub fn mode(&self, direction: Direction) -> ExecutionMode {
        self.definition.mode(direction)
    }

    /// The SQL files of `direction`.
    pub fn direction_files(&self, direction: Direction) -> &'static DirectionFiles {
        self.files.files(direction)
    }

    /// A migration can be reverted when it has down files.
    pub fn is_reversible(&self) -> bool {
        !self.files.down.has_no_work_files()
    }

    /// Whether the migration has Rust code.
    pub fn has_code(&self) -> bool {
        self.definition.code.is_some()
    }

    /// Create the migration's code, if it has any.
    pub fn instantiate_code(&self) -> Option<Box<dyn MigrationCode>> {
        self.definition.code.map(|factory| factory())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(sql: &'static str) -> EmbeddedMigration {
        let files: &'static [SqlFile] = Box::leak(Box::new([SqlFile { file_name: "up.pre.sql", sql }]));
        EmbeddedMigration {
            id: "m",
            up: DirectionFiles { pre: files, post: &[], abort: None },
            down: DirectionFiles::EMPTY,
            depends_on: &[],
            copy_of: None,
        }
    }

    fn checksum_of(sql: &'static str) -> MigrationChecksum {
        MigrationChecksum::of(&files(sql), &MigrationDefinition::defaults("m"))
    }

    #[test]
    fn checksum_ignores_crlf_and_a_byte_order_mark_but_not_content() {
        let lf = checksum_of("CREATE TABLE t ();\nCREATE INDEX ON t ();\n");
        assert_eq!(checksum_of("CREATE TABLE t ();\r\nCREATE INDEX ON t ();\r\n"), lf);
        assert_eq!(checksum_of("\u{feff}CREATE TABLE t ();\nCREATE INDEX ON t ();\n"), lf);
        assert_ne!(checksum_of("CREATE TABLE u ();\nCREATE INDEX ON t ();\n"), lf);
    }

    #[test]
    fn checksum_covers_how_the_migration_runs() {
        let sql = files("CREATE TABLE t ();");
        let default = MigrationChecksum::of(&sql, &MigrationDefinition::defaults("m"));
        let phased = MigrationDefinition {
            up: ExecutionMode::Phased { resumable: true, abortable: false },
            ..MigrationDefinition::defaults("m")
        };
        assert_ne!(MigrationChecksum::of(&sql, &phased), default);
        let described = MigrationDefinition { tables_receiving_new_xmin: &["t"], ..MigrationDefinition::defaults("m") };
        assert_eq!(MigrationChecksum::of(&sql, &described), default, "descriptions do not count");
    }
}
