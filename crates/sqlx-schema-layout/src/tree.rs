//! Where a migration set's files are, and reading its migration folders.
//!
//! ```text
//! <crate>/
//!   Cargo.toml              [package.metadata.sqlx-schema] settings = "...", migrations = "..." (optional)
//!   sqlx-schema.toml        the settings file (see [`crate::settings`])
//!   migrations/
//!     rel/R1/0001_create_person/up.pre.sql
//!     rel/R2/0004_split_name/...
//!     rel/R2/schema.json    R2's expected schema (or schema.yaml), and schema.sql for review
//!     dev/0010_add_phone/...
//!     proposals/R4/         squash and release proposals under review
//! ```
//!
//! A folder's migrations run in the order of their ids' prefixes.

use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::files::{MigrationDirectory, is_ignored_file_name, scan_migration_directory_at};
use crate::naming::NamingScheme;
use crate::problems::Problems;
use crate::settings::{MIGRATIONS_DIRECTORY, SETTINGS_FILE, SchemaFileFormat, Settings};

/// The table of a crate's `Cargo.toml` that renames the settings file or the
/// migrations folder.
pub const CARGO_METADATA_TABLE: &str = "sqlx-schema";

/// Where a migration set's files are: the crate, its settings file and
/// migrations folder, and the folder names and naming scheme the settings
/// choose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationsLayout {
    /// The crate's directory (where its `Cargo.toml` is).
    pub crate_directory: PathBuf,
    /// The settings file, relative to the crate directory.
    pub settings_file: PathBuf,
    /// The migrations folder, relative to the crate directory.
    pub migrations_directory: PathBuf,
    /// Folder of the released migrations, inside the migrations folder.
    pub released_directory: String,
    /// Folder of the development migrations, inside the migrations folder.
    pub development_directory: String,
    /// How migration ids start.
    pub naming: NamingScheme,
}

/// The folder a migration is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MigrationFolder {
    /// `<released>/<release>/`.
    Release(String),
    /// `<development>/`.
    Development,
}

/// Name (without extension) of a release's expected schema files in its
/// folder: `schema.json` or `schema.yaml`, and `schema.sql` for review.
pub const EXPECTED_SCHEMA_FILE_STEM: &str = "schema";

/// A release's expected schema files, as found in its folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpectedSchemaFiles {
    /// `schema.json` or `schema.yaml`, and which.
    pub schema: (PathBuf, SchemaFileFormat),
    /// `schema.sql`, if there is one.
    pub sql: Option<PathBuf>,
}

/// A release's folder as read from disk.
#[derive(Debug)]
pub struct ReleaseFolder {
    /// The release's name.
    pub name: String,
    /// Its migrations, in run order.
    pub migrations: Vec<MigrationDirectory>,
    /// Its expected schema, written when it was cut (releases cut before
    /// sqlx-schema 0.3 have none).
    pub expected_schema: Option<ExpectedSchemaFiles>,
}

/// Every migration folder of a set, as read from disk.
#[derive(Debug)]
pub struct MigrationTree {
    /// The releases, in the settings file's order (a release without a
    /// folder has no migrations).
    pub releases: Vec<ReleaseFolder>,
    /// The development migrations, in run order.
    pub development: Vec<MigrationDirectory>,
}

/// Problems found while reading a migration set.
#[derive(Debug)]
pub struct TreeError {
    /// Every problem found, so all can be fixed at once.
    pub problems: Problems,
}

impl fmt::Display for TreeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(formatter, "the migrations have problems:")?;
        for problem in &self.problems {
            writeln!(formatter, "  - {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for TreeError {}

impl MigrationsLayout {
    /// The layout of the crate in `crate_directory`: the settings file and
    /// migrations folder its `Cargo.toml` names (or the defaults), with the
    /// settings read from that file.
    pub fn locate(crate_directory: &Path) -> Result<(MigrationsLayout, Settings), TreeError> {
        Self::locate_set(crate_directory, None)
    }

    /// Like [`MigrationsLayout::locate`]; with `set_directory` (relative to
    /// the crate directory, inside it) the migration set is not at the crate
    /// root but in that folder: `<set>/sqlx-schema.toml` and
    /// `<set>/migrations/`, and `Cargo.toml` is not read.
    pub fn locate_set(
        crate_directory: &Path,
        set_directory: Option<&Path>,
    ) -> Result<(MigrationsLayout, Settings), TreeError> {
        let (settings_file, migrations_directory) = match set_directory {
            None => cargo_metadata_paths(crate_directory)?,
            Some(set) if is_inside_crate(set) => (set.join(SETTINGS_FILE), set.join(MIGRATIONS_DIRECTORY)),
            Some(set) => {
                return Err(TreeError {
                    problems: Problems::one(format!("`{}` must be a relative path inside the crate", set.display())),
                });
            }
        };
        let settings_path = crate_directory.join(&settings_file);
        if !settings_path.is_file() {
            return Err(TreeError {
                problems: Problems::one(format!(
                    "{} is missing; it holds the release tree and the settings of the migrations",
                    portable(&settings_file)
                )),
            });
        }
        let settings = Settings::read(&settings_path).map_err(|error| TreeError {
            problems: error.problems.iter().map(|problem| format!("{}: {problem}", portable(&settings_file))).collect(),
        })?;
        let layout = MigrationsLayout::new(crate_directory, settings_file, migrations_directory, &settings);
        Ok((layout, settings))
    }

    /// The layout of a crate whose settings file and migrations folder
    /// (relative to `crate_directory`) are known, with `settings` read from it.
    pub fn new(
        crate_directory: &Path,
        settings_file: impl Into<PathBuf>,
        migrations_directory: impl Into<PathBuf>,
        settings: &Settings,
    ) -> Self {
        MigrationsLayout {
            crate_directory: crate_directory.to_owned(),
            settings_file: settings_file.into(),
            migrations_directory: migrations_directory.into(),
            released_directory: settings.released_directory.clone(),
            development_directory: settings.development_directory.clone(),
            naming: settings.naming,
        }
    }

    /// The same layout in another crate directory (e.g. a copy of the crate).
    pub fn in_directory(&self, crate_directory: &Path) -> Self {
        MigrationsLayout { crate_directory: crate_directory.to_owned(), ..self.clone() }
    }

    /// The settings file.
    pub fn settings_path(&self) -> PathBuf {
        self.crate_directory.join(&self.settings_file)
    }

    /// The migrations folder.
    pub fn migrations_path(&self) -> PathBuf {
        self.crate_directory.join(&self.migrations_directory)
    }

    /// The folder of the released migrations.
    pub fn released_path(&self) -> PathBuf {
        self.migrations_path().join(&self.released_directory)
    }

    /// The folder of release `name`'s migrations.
    pub fn release_path(&self, name: &str) -> PathBuf {
        self.released_path().join(name)
    }

    /// A release's expected schema file in `format` (`schema.json`,
    /// `schema.yaml`).
    pub fn expected_schema_path(&self, release: &str, format: SchemaFileFormat) -> PathBuf {
        self.release_path(release).join(format!("{EXPECTED_SCHEMA_FILE_STEM}.{}", format.extension()))
    }

    /// A release's expected schema rendered as SQL, for review (`schema.sql`).
    pub fn schema_sql_path(&self, release: &str) -> PathBuf {
        self.release_path(release).join(format!("{EXPECTED_SCHEMA_FILE_STEM}.sql"))
    }

    /// The folder of the development migrations.
    pub fn development_path(&self) -> PathBuf {
        self.migrations_path().join(&self.development_directory)
    }

    /// The folder of proposals under review.
    pub fn proposals_path(&self) -> PathBuf {
        self.migrations_path().join(crate::PROPOSALS_DIRECTORY)
    }

    /// The path of `folder`.
    pub fn folder_path(&self, folder: &MigrationFolder) -> PathBuf {
        match folder {
            MigrationFolder::Release(name) => self.release_path(name),
            MigrationFolder::Development => self.development_path(),
        }
    }

    /// `path` relative to the crate directory with `/` separators, for
    /// messages that do not depend on where the crate is checked out or on
    /// the system.
    pub fn relative(&self, path: &Path) -> String {
        portable(path.strip_prefix(&self.crate_directory).unwrap_or(path))
    }

    /// Read every migration folder: each release folder must be a release of
    /// `settings`, each migration id must follow the naming scheme, prefixes
    /// are unique within a folder and ids across the set.
    pub fn scan(&self, settings: &Settings) -> Result<MigrationTree, TreeError> {
        let mut scanner = TreeScanner { layout: self, problems: Problems::new() };
        let tree = scanner.tree(settings);
        scanner.problems.into_result(tree, |problems| TreeError { problems })
    }
}

/// The settings file and migrations folder `Cargo.toml` names, relative to
/// the crate directory.
fn cargo_metadata_paths(crate_directory: &Path) -> Result<(PathBuf, PathBuf), TreeError> {
    let defaults = (PathBuf::from(SETTINGS_FILE), PathBuf::from(MIGRATIONS_DIRECTORY));
    let manifest_path = crate_directory.join("Cargo.toml");
    let Ok(text) = fs::read_to_string(&manifest_path) else { return Ok(defaults) };
    let fail = |problem: String| TreeError { problems: Problems::one(format!("Cargo.toml: {problem}")) };
    let document = text.parse::<toml_edit::DocumentMut>().map_err(|error| fail(format!("not valid TOML: {error}")))?;
    let metadata = document
        .get("package")
        .and_then(|package| package.get("metadata"))
        .and_then(|metadata| metadata.get(CARGO_METADATA_TABLE));
    let Some(metadata) = metadata else { return Ok(defaults) };
    let context = format!("[package.metadata.{CARGO_METADATA_TABLE}]");
    let Some(table) = metadata.as_table_like() else { return Err(fail(format!("{context} must be a table"))) };
    let mut problems = Problems::new();
    for (key, _) in table.iter() {
        if key != "settings" && key != "migrations" {
            problems.push(format!("Cargo.toml: {context}: unknown key `{key}`"));
        }
    }
    let mut path = |key: &str, default: PathBuf| match table.get(key) {
        None => default,
        Some(item) => match item.as_str().map(PathBuf::from) {
            Some(path) if is_inside_crate(&path) => path,
            _ => {
                problems.push(format!("Cargo.toml: {context}: `{key}` must be a relative path inside the crate"));
                default
            }
        },
    };
    let paths = (path("settings", defaults.0), path("migrations", defaults.1));
    problems.into_result(paths, |problems| TreeError { problems })
}

/// A relative path without `..`, so it stays inside the crate.
pub(crate) fn is_inside_crate(path: &Path) -> bool {
    path.components().next().is_some()
        && path.components().all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

/// Reads the migration folders, collecting every problem.
struct TreeScanner<'layout> {
    layout: &'layout MigrationsLayout,
    problems: Problems,
}

impl TreeScanner<'_> {
    fn tree(&mut self, settings: &Settings) -> MigrationTree {
        let layout = self.layout;
        let migrations_path = layout.migrations_path();
        if !migrations_path.is_dir() {
            self.problems.push(format!("the migrations folder {} is missing", portable(&layout.migrations_directory)));
            return MigrationTree { releases: Vec::new(), development: Vec::new() };
        }
        for path in self.entries(&migrations_path) {
            let name = file_name(&path);
            let known =
                [layout.released_directory.as_str(), layout.development_directory.as_str(), crate::PROPOSALS_DIRECTORY];
            if !known.contains(&name.as_str()) || !path.is_dir() {
                self.problems.push(format!(
                    "{} does not belong in the migrations folder, which holds only `{}/`, `{}/` and `{}/`",
                    layout.relative(&path),
                    known[0],
                    known[1],
                    known[2]
                ));
            }
        }

        let released_path = layout.released_path();
        if released_path.is_dir() {
            for path in self.entries(&released_path) {
                let name = file_name(&path);
                if !path.is_dir() || settings.release(&name).is_none() {
                    self.problems.push(format!(
                        "{} is not the folder of a release in {}",
                        layout.relative(&path),
                        portable(&layout.settings_file)
                    ));
                }
            }
        }
        let releases = settings
            .releases
            .iter()
            .map(|release| {
                let folder = layout.release_path(&release.name);
                ReleaseFolder {
                    name: release.name.clone(),
                    migrations: self.folder(&folder, true),
                    expected_schema: self.expected_schema(&folder),
                }
            })
            .collect();
        let development = self.folder(&layout.development_path(), false);
        let tree = MigrationTree { releases, development };
        self.check_unique_ids(&tree);
        tree
    }

    /// The expected schema files of a release folder.
    fn expected_schema(&mut self, folder: &Path) -> Option<ExpectedSchemaFiles> {
        let candidates: Vec<(PathBuf, SchemaFileFormat)> = [SchemaFileFormat::Json, SchemaFileFormat::Yaml]
            .into_iter()
            .map(|format| (folder.join(format!("{EXPECTED_SCHEMA_FILE_STEM}.{}", format.extension())), format))
            .filter(|(path, _)| path.is_file())
            .collect();
        let sql = folder.join(format!("{EXPECTED_SCHEMA_FILE_STEM}.sql"));
        let sql = sql.is_file().then_some(sql);
        match candidates.as_slice() {
            [] => {
                if let Some(sql) = &sql {
                    self.problems.push(format!(
                        "{} has no schema.json or schema.yaml beside it; it is only a rendering of one",
                        self.layout.relative(sql)
                    ));
                }
                None
            }
            [schema] => Some(ExpectedSchemaFiles { schema: schema.clone(), sql }),
            _ => {
                self.problems
                    .push(format!("{} has both schema.json and schema.yaml; keep one", self.layout.relative(folder)));
                None
            }
        }
    }

    /// The migrations of one folder in run order; a missing folder has
    /// none. A release folder may also hold its expected schema files.
    fn folder(&mut self, folder: &Path, release: bool) -> Vec<MigrationDirectory> {
        if !folder.exists() {
            return Vec::new();
        }
        let mut migrations: Vec<(u64, MigrationDirectory)> = Vec::new();
        for path in self.entries(folder) {
            let id = file_name(&path);
            let relative = self.layout.relative(&path);
            let schema_file = ["json", "yaml", "sql"]
                .iter()
                .any(|extension| id == format!("{EXPECTED_SCHEMA_FILE_STEM}.{extension}"));
            if release && schema_file && path.is_file() {
                continue;
            }
            if !path.is_dir() {
                self.problems.push(format!("{relative} is not a directory; each migration is a directory"));
                continue;
            }
            let order = match self.layout.naming.order_key(&id) {
                Ok(order) => order,
                Err(problem) => {
                    self.problems.push(format!("{relative}: {problem}"));
                    continue;
                }
            };
            match scan_migration_directory_at(&path) {
                Ok(migration) => {
                    if let Some((_, other)) = migrations.iter().find(|(other_order, _)| *other_order == order) {
                        self.problems.push(format!(
                            "{relative} and {} have the same prefix; give one the next free prefix",
                            other.migration_id
                        ));
                    }
                    migrations.push((order, migration));
                }
                // The problems name the migration already.
                Err(error) => self.problems.extend(error.problems),
            }
        }
        migrations.sort_by(|(first_order, first), (second_order, second)| {
            first_order.cmp(second_order).then_with(|| first.migration_id.cmp(&second.migration_id))
        });
        migrations.into_iter().map(|(_, migration)| migration).collect()
    }

    /// The same id in two folders would be one migration in two places.
    fn check_unique_ids(&mut self, tree: &MigrationTree) {
        let mut seen: Vec<(&str, String)> = Vec::new();
        let folders = tree
            .releases
            .iter()
            .map(|release| (format!("{}/{}", self.layout.released_directory, release.name), &release.migrations))
            .chain(std::iter::once((self.layout.development_directory.clone(), &tree.development)));
        for (folder, migrations) in folders {
            for migration in migrations {
                match seen.iter().find(|(id, _)| *id == migration.migration_id) {
                    Some((id, other)) => self.problems.push(format!(
                        "migration {id} is both in {other} and in {folder}; migration ids must be unique"
                    )),
                    None => seen.push((&migration.migration_id, folder.clone())),
                }
            }
        }
    }

    /// The entries of a directory except ignored files, sorted.
    fn entries(&mut self, directory: &Path) -> Vec<PathBuf> {
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) => {
                self.problems.push(format!("cannot read {}: {error}", self.layout.relative(directory)));
                return Vec::new();
            }
        };
        let mut paths = Vec::new();
        for entry in entries {
            match entry {
                Ok(entry) if is_ignored_file_name(&entry.file_name().to_string_lossy()) => {}
                Ok(entry) => paths.push(entry.path()),
                Err(error) => {
                    self.problems.push(format!("cannot read an entry of {}: {error}", self.layout.relative(directory)))
                }
            }
        }
        paths.sort();
        paths
    }
}

/// `path` with `/` separators, the same on every system.
fn portable(path: &Path) -> String {
    path.components().map(|component| component.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

impl MigrationTree {
    /// Every migration with its folder, releases first, in run order per folder.
    pub fn migrations(&self) -> impl Iterator<Item = (MigrationFolder, &MigrationDirectory)> {
        self.releases
            .iter()
            .flat_map(|release| {
                release.migrations.iter().map(|migration| (MigrationFolder::Release(release.name.clone()), migration))
            })
            .chain(self.development.iter().map(|migration| (MigrationFolder::Development, migration)))
    }

    /// The migration `id` and its folder.
    pub fn find(&self, id: &str) -> Option<(MigrationFolder, &MigrationDirectory)> {
        self.migrations().find(|(_, migration)| migration.migration_id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A crate directory under the temp directory, removed when dropped.
    struct CrateDirectory(PathBuf);

    impl CrateDirectory {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("sqlx_schema_layout_tree_{}_{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            CrateDirectory(path)
        }

        fn write(&self, relative: &str, text: &str) -> &Self {
            let path = self.0.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
            self
        }

        fn scan(&self) -> Result<MigrationTree, String> {
            let (layout, settings) = MigrationsLayout::locate(&self.0).map_err(|error| error.problems.join("\n"))?;
            layout.scan(&settings).map_err(|error| error.problems.join("\n"))
        }
    }

    impl Drop for CrateDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const SETTINGS: &str = "[releases.R1]\n[releases.\"1.1\"]\nparent = \"R1\"\n[development]\nparent = \"1.1\"\n";

    #[test]
    fn reads_the_folders_in_prefix_order() {
        let directory = CrateDirectory::new("order");
        directory
            .write("sqlx-schema.toml", SETTINGS)
            .write("migrations/rel/R1/0002_b/up.pre.sql", "SELECT 2;")
            .write("migrations/rel/R1/0001_a/up.pre.sql", "SELECT 1;")
            .write("migrations/rel/R1/10000_z/up.pre.sql", "SELECT 3;")
            .write("migrations/dev/0003_c/up.pre.sql", "SELECT 4;")
            .write("migrations/proposals/R2/squash.toml", "")
            .write("migrations/.DS_Store", "");
        let tree = directory.scan().unwrap();
        let ids = |migrations: &[MigrationDirectory]| {
            migrations.iter().map(|migration| migration.migration_id.clone()).collect::<Vec<_>>()
        };
        assert_eq!(ids(&tree.releases[0].migrations), ["0001_a", "0002_b", "10000_z"]);
        assert!(tree.releases[1].migrations.is_empty(), "a release without a folder has no migrations");
        assert_eq!(ids(&tree.development), ["0003_c"]);
        assert_eq!(tree.find("0002_b").unwrap().0, MigrationFolder::Release("R1".into()));
    }

    #[test]
    fn every_problem_is_reported() {
        let directory = CrateDirectory::new("problems");
        directory
            .write("sqlx-schema.toml", SETTINGS)
            .write("migrations/rel/R1/0001_a/up.pre.sql", "SELECT 1;")
            .write("migrations/rel/R1/0001_b/up.pre.sql", "SELECT 1;")
            .write("migrations/rel/R9/0005_x/up.pre.sql", "SELECT 1;")
            .write("migrations/dev/0001_a/up.pre.sql", "SELECT 1;")
            .write("migrations/dev/12_short/up.pre.sql", "SELECT 1;")
            .write("migrations/dev/0004_d/sideways.sql", "SELECT 1;")
            .write("migrations/stray.sql", "SELECT 1;");
        let problems = directory.scan().unwrap_err();
        for expected in [
            "have the same prefix",
            "migrations/rel/R9 is not the folder of a release in sqlx-schema.toml",
            "migration 0001_a is both in rel/R1 and in dev",
            "needs a prefix of at least 4 digits",
            "invalid migration file name `sideways.sql`",
            "migrations/stray.sql does not belong in the migrations folder",
        ] {
            assert!(
                problems.contains(&expected.replace('/', std::path::MAIN_SEPARATOR_STR)) || problems.contains(expected),
                "{expected:?} not in:\n{problems}"
            );
        }
    }

    #[test]
    fn cargo_metadata_renames_the_settings_file_and_migrations_folder() {
        let directory = CrateDirectory::new("renamed");
        directory
            .write(
                "Cargo.toml",
                "[package]\nname = \"x\"\n[package.metadata.sqlx-schema]\nsettings = \"db/schema.toml\"\nmigrations = \"db/sql\"\n",
            )
            .write("db/schema.toml", "naming = \"timestamp\"\ndevelopment_folder = \"wip\"\n")
            .write("db/sql/wip/20261129143005_a/up.pre.sql", "SELECT 1;");
        let (layout, _) = MigrationsLayout::locate(&directory.0).unwrap();
        assert_eq!(layout.settings_file, Path::new("db/schema.toml"));
        assert_eq!(layout.development_path(), directory.0.join("db/sql/wip"));
        assert_eq!(directory.scan().unwrap().development[0].migration_id, "20261129143005_a");

        directory
            .write("Cargo.toml", "[package]\nname = \"x\"\n[package.metadata.sqlx-schema]\nsettings = \"../x.toml\"\n");
        let problems = MigrationsLayout::locate(&directory.0).unwrap_err().problems.join("\n");
        assert!(problems.contains("`settings` must be a relative path inside the crate"), "{problems}");
    }

    #[test]
    fn a_missing_settings_file_is_named() {
        let directory = CrateDirectory::new("missing");
        let problems = directory.scan().unwrap_err();
        assert!(problems.starts_with("sqlx-schema.toml is missing"), "{problems}");
    }
}
