//! Migration directories: parsing file names, scanning a migrations
//! directory, and loading a migration's SQL at runtime.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::problems::Problems;

/// Whether a file belongs to the up (apply) or down (revert) direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileDirection {
    /// `up.*.sql`
    Up,
    /// `down.*.sql`
    Down,
}

/// Which part of a direction a file belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FilePhase {
    /// `*.pre[.n].sql`: before the code, in one transaction.
    Pre,
    /// `*.post[.n].sql`: after the code, in one transaction.
    Post,
    /// `*.abort.sql`: undoes the pre phase when a half-done direction is aborted.
    Abort,
}

/// A parsed migration file name such as `up.pre.2.sql`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MigrationFileName {
    /// The direction the file belongs to.
    pub direction: FileDirection,
    /// The phase it belongs to.
    pub phase: FilePhase,
    /// Order among files of the same direction and phase (1 when unnumbered).
    pub order: u32,
}

/// A file name that does not follow the migration file layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidMigrationFileName {
    /// The rejected name.
    pub file_name: String,
    /// What is wrong with it.
    pub reason: &'static str,
}

impl fmt::Display for InvalidMigrationFileName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "invalid migration file name `{}`: {} (expected up|down.pre|post[.<number>].sql or up|down.abort.sql)",
            self.file_name, self.reason
        )
    }
}

impl std::error::Error for InvalidMigrationFileName {}

impl MigrationFileName {
    /// Parse a file name like `up.pre.sql`, `down.post.3.sql` or `up.abort.sql`.
    pub fn parse(file_name: &str) -> Result<Self, InvalidMigrationFileName> {
        let invalid = |reason| InvalidMigrationFileName { file_name: file_name.to_owned(), reason };
        let stem = file_name.strip_suffix(".sql").ok_or_else(|| invalid("must end with .sql"))?;
        let parts: Vec<&str> = stem.split('.').collect();

        let direction = match parts.first() {
            Some(&"up") => FileDirection::Up,
            Some(&"down") => FileDirection::Down,
            _ => return Err(invalid("must start with `up.` or `down.`")),
        };
        let phase = match parts.get(1) {
            Some(&"pre") => FilePhase::Pre,
            Some(&"post") => FilePhase::Post,
            Some(&"abort") => FilePhase::Abort,
            _ => return Err(invalid("second part must be `pre`, `post` or `abort`")),
        };
        let order = match (parts.get(2), parts.len()) {
            (None, 2) => 1,
            (Some(number), 3) if phase != FilePhase::Abort => {
                number.parse().map_err(|_| invalid("order must be a number"))?
            }
            (Some(_), 3) => return Err(invalid("abort files cannot be numbered")),
            _ => return Err(invalid("too many parts")),
        };
        Ok(MigrationFileName { direction, phase, order })
    }
}

/// The SQL files of one direction of a migration, as file paths.
#[derive(Debug, Default)]
pub struct DirectionFilePaths {
    /// Pre files by order number.
    pub pre: BTreeMap<u32, PathBuf>,
    /// Post files by order number.
    pub post: BTreeMap<u32, PathBuf>,
    /// The abort file, if any.
    pub abort: Option<PathBuf>,
}

/// The files of one migration directory.
#[derive(Debug)]
pub struct MigrationDirectory {
    /// The directory name, which is the migration id.
    pub migration_id: String,
    /// Files of the up direction.
    pub up: DirectionFilePaths,
    /// Files of the down direction.
    pub down: DirectionFilePaths,
    /// The migration's [`MIGRATION_FILE`](crate::MIGRATION_FILE), if it has one.
    pub manifest: Option<crate::MigrationManifest>,
    /// Path of that file.
    pub manifest_path: Option<PathBuf>,
}

/// Problems found while scanning a migrations directory.
#[derive(Debug)]
pub struct ScanError {
    /// Every problem found, so all can be fixed at once.
    pub problems: Vec<String>,
}

impl fmt::Display for ScanError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(formatter, "migrations directory has problems:")?;
        for problem in &self.problems {
            writeln!(formatter, "  - {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ScanError {}

/// Same rule as `MigrationId::is_valid` in `sqlx-schema`, checked here so a
/// bad directory name fails the build.
///
/// Migration ids become directory names, database values and Rust string
/// literals, so they are restricted to lowercase letters, digits and `_`.
pub fn is_valid_migration_id(migration_id: &str) -> bool {
    !migration_id.is_empty()
        && migration_id.len() <= 100
        && migration_id
            .chars()
            .all(|character| character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_')
}

/// Files that editors and operating systems leave in directories, which are
/// not part of any migration: dotfiles (`.DS_Store`, `.gitkeep`, vim swap
/// files), backups ending in `~`, `Thumbs.db` and `desktop.ini`.
pub fn is_ignored_file_name(file_name: &str) -> bool {
    file_name.starts_with('.')
        || file_name.ends_with('~')
        || file_name.eq_ignore_ascii_case("thumbs.db")
        || file_name.eq_ignore_ascii_case("desktop.ini")
}

/// Read every migration directory under `migrations_directory`, sorted by
/// migration id. [`RELEASES_FILE`](crate::RELEASES_FILE) and
/// [`PROPOSALS_DIRECTORY`](crate::PROPOSALS_DIRECTORY) are not migrations and
/// are skipped.
pub fn scan_migrations_directory(migrations_directory: &Path) -> Result<Vec<MigrationDirectory>, ScanError> {
    let mut scanner = Scanner::default();
    let migrations = scanner.migrations(migrations_directory);
    scanner.problems.into_result(migrations, |problems| ScanError { problems })
}

/// Read the files of one migration directory, whose name is the id.
pub fn scan_migration_directory_at(migration_path: &Path) -> Result<MigrationDirectory, ScanError> {
    let mut scanner = Scanner::default();
    let migration_id = migration_path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let migration = if is_valid_migration_id(&migration_id) {
        scanner.migration(migration_path, migration_id)
    } else {
        scanner.problems.push(invalid_migration_id(&migration_id));
        None
    };
    match migration {
        Some(migration) => scanner.problems.into_result(migration, |problems| ScanError { problems }),
        None => Err(ScanError { problems: scanner.problems.into_vec() }),
    }
}

fn invalid_migration_id(migration_id: &str) -> String {
    format!("migration id `{migration_id}` may only contain lowercase letters, digits and `_`")
}

/// Reads migration directories, collecting every problem it finds.
#[derive(Default)]
struct Scanner {
    problems: Problems,
}

impl Scanner {
    /// The migrations under `migrations_directory` that could be read.
    fn migrations(&mut self, migrations_directory: &Path) -> Vec<MigrationDirectory> {
        let mut migrations = Vec::new();
        for migration_path in self.listed_paths(migrations_directory) {
            let migration_id = migration_path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if migration_id == crate::RELEASES_FILE || migration_id == crate::PROPOSALS_DIRECTORY {
                continue;
            }
            if !migration_path.is_dir() {
                // Named relative to the migrations directory the macro call names,
                // so the message does not depend on where the crate is checked out.
                self.problems.push(format!("`{migration_id}` is not a directory; each migration is a directory"));
                continue;
            }
            if !is_valid_migration_id(&migration_id) {
                self.problems.push(invalid_migration_id(&migration_id));
                continue;
            }
            if let Some(migration) = self.migration(&migration_path, migration_id) {
                migrations.push(migration);
            }
        }
        migrations
    }

    /// The entries of a directory except ignored files, sorted so problems
    /// are reported the same way on every filesystem. A directory or entry
    /// that cannot be read is a problem, not something to skip silently.
    fn listed_paths(&mut self, directory: &Path) -> Vec<PathBuf> {
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) => {
                self.problems.push(format!("cannot read {}: {error}", directory.display()));
                return Vec::new();
            }
        };
        let mut paths = Vec::new();
        for entry in entries {
            match entry {
                Ok(entry) if is_ignored_file_name(&entry.file_name().to_string_lossy()) => {}
                Ok(entry) => paths.push(entry.path()),
                Err(error) => self.problems.push(format!("cannot read an entry of {}: {error}", directory.display())),
            }
        }
        paths.sort();
        paths
    }

    /// The files of one migration directory, or `None` when it has problems.
    fn migration(&mut self, migration_path: &Path, migration_id: String) -> Option<MigrationDirectory> {
        let problems_before = self.problems.len();
        let mut migration = MigrationDirectory {
            migration_id,
            up: DirectionFilePaths::default(),
            down: DirectionFilePaths::default(),
            manifest: None,
            manifest_path: None,
        };
        for path in self.listed_paths(migration_path) {
            let file_name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let context = format!("migration {}", migration.migration_id);
            if file_name == crate::MIGRATION_FILE {
                match crate::MigrationManifest::read(&path) {
                    Ok(manifest) => migration.manifest = Some(manifest),
                    Err(error) => self.problems.extend_in(&context, error.problems),
                }
                migration.manifest_path = Some(path);
                continue;
            }
            let parsed = match MigrationFileName::parse(&file_name) {
                Ok(parsed) => parsed,
                Err(error) => {
                    self.problems.push(format!("{context}: {error}"));
                    continue;
                }
            };
            if !migration.add_file(parsed, path) {
                self.problems.push(format!(
                    "{context}: `{file_name}` has the same direction, phase and order as another file \
                     (an unnumbered file counts as number 1)"
                ));
            }
        }
        (self.problems.len() == problems_before).then_some(migration)
    }
}

impl MigrationDirectory {
    /// Record the file at `path`; false when another file already has its
    /// direction, phase and order.
    fn add_file(&mut self, name: MigrationFileName, path: PathBuf) -> bool {
        let files = match name.direction {
            FileDirection::Up => &mut self.up,
            FileDirection::Down => &mut self.down,
        };
        match name.phase {
            FilePhase::Pre => files.pre.insert(name.order, path).is_none(),
            FilePhase::Post => files.post.insert(name.order, path).is_none(),
            FilePhase::Abort => files.abort.replace(path).is_none(),
        }
    }
}

/// One SQL file read into memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedSqlFile {
    /// The file's name, e.g. `up.pre.2.sql`.
    pub file_name: String,
    /// Its contents.
    pub sql: String,
}

/// The SQL files of one direction, read into memory, in run order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadedDirectionFiles {
    /// Pre files in order.
    pub pre: Vec<LoadedSqlFile>,
    /// Post files in order.
    pub post: Vec<LoadedSqlFile>,
    /// The abort file, if any.
    pub abort: Option<LoadedSqlFile>,
}

/// A migration directory read into memory, e.g. an edited squash proposal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedMigration {
    /// The directory name.
    pub migration_id: String,
    /// Files of the up direction.
    pub up: LoadedDirectionFiles,
    /// Files of the down direction.
    pub down: LoadedDirectionFiles,
    /// Dependencies declared in its `migration.toml`.
    pub depends_on: Vec<crate::DeclaredDependency>,
    /// The original, when its `migration.toml` says it is a backport copy.
    pub copy_of: Option<String>,
}

impl MigrationDirectory {
    /// Read every file of this migration.
    pub fn load(&self) -> std::io::Result<LoadedMigration> {
        Ok(LoadedMigration {
            migration_id: self.migration_id.clone(),
            up: load_direction(&self.up)?,
            down: load_direction(&self.down)?,
            depends_on: self.manifest.as_ref().map(|manifest| manifest.depends_on.clone()).unwrap_or_default(),
            copy_of: self.manifest.as_ref().and_then(|manifest| manifest.copy_of.clone()),
        })
    }

    /// Every file path of both directions.
    pub fn all_paths(&self) -> impl Iterator<Item = &PathBuf> {
        [&self.up, &self.down]
            .into_iter()
            .flat_map(|files| files.pre.values().chain(files.post.values()).chain(files.abort.iter()))
    }
}

fn load_file(path: &Path) -> std::io::Result<LoadedSqlFile> {
    Ok(LoadedSqlFile {
        file_name: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
        sql: fs::read_to_string(path)?,
    })
}

fn load_direction(files: &DirectionFilePaths) -> std::io::Result<LoadedDirectionFiles> {
    Ok(LoadedDirectionFiles {
        pre: files.pre.values().map(|path| load_file(path)).collect::<Result<_, _>>()?,
        post: files.post.values().map(|path| load_file(path)).collect::<Result<_, _>>()?,
        abort: files.abort.as_deref().map(load_file).transpose()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_names() {
        assert_eq!(
            MigrationFileName::parse("up.pre.sql").unwrap(),
            MigrationFileName { direction: FileDirection::Up, phase: FilePhase::Pre, order: 1 }
        );
        assert_eq!(MigrationFileName::parse("down.post.3.sql").unwrap().order, 3);
        assert_eq!(MigrationFileName::parse("up.abort.sql").unwrap().phase, FilePhase::Abort);
    }

    #[test]
    fn editor_and_operating_system_files_are_ignored() {
        let root = std::env::temp_dir().join(format!("sqlx_schema_layout_ignored_{}", std::process::id()));
        let migration = root.join("r1_0001_create");
        fs::create_dir_all(&migration).unwrap();
        for (path, contents) in [
            (migration.join("up.pre.sql"), "SELECT 1;"),
            (migration.join(".up.pre.sql.swp"), "x"),
            (migration.join("up.pre.sql~"), "x"),
            (root.join(".DS_Store"), "x"),
            (root.join("Thumbs.db"), "x"),
            (root.join(".gitkeep"), ""),
        ] {
            fs::write(path, contents).unwrap();
        }
        let scanned = scan_migrations_directory(&root);
        let _ = fs::remove_dir_all(&root);
        let migrations = scanned.unwrap();
        assert_eq!(migrations.len(), 1);
        assert_eq!(migrations[0].up.pre.len(), 1);
        assert!(!is_ignored_file_name("up.pre.sql.orig"), "merge leftovers are reported, not hidden");
    }

    #[test]
    fn rejects_invalid_names() {
        for name in ["up.sql", "sideways.pre.sql", "up.pre.x.sql", "up.abort.2.sql", "up.pre.1.2.sql", "up.pre.txt"] {
            assert!(MigrationFileName::parse(name).is_err(), "{name} should be rejected");
        }
    }

    #[test]
    fn validates_migration_ids() {
        assert!(is_valid_migration_id("r2_0001_split_name"));
        assert!(!is_valid_migration_id("R2-split"));
        assert!(!is_valid_migration_id(""));
    }
}
