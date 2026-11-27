//! Checking that the migrations directory on disk is the one this binary
//! was built from.
//!
//! Commands that write to the migrations directory (`squash accept`,
//! `release accept`, ...) plan with the catalog compiled into the binary but
//! edit the files on disk. When the two differ (new migrations were pulled
//! and not rebuilt, an original was edited, the binary comes from another
//! checkout), the edit would be based on the wrong state, so such commands
//! call [`ensure_source_matches`] first and refuse.

use std::collections::BTreeSet;
use std::path::Path;

use sqlx_schema_layout::{
    LoadedDirectionFiles, LoadedMigration, RELEASES_FILE, ReleasesFile, scan_migration_directory_at,
};

use crate::catalog::MigrationCatalog;
use crate::error::Error;
use crate::migration::{Direction, DirectionFiles, MigrationId};
use crate::release::ReleaseKind;

/// Refuse unless `migrations_directory` matches the build: its
/// `releases.toml` describes exactly the catalog's releases, development
/// and `satisfies` links, and each of `migrations` has the same files on
/// disk as embedded (SQL files and `migration.toml`; CRLF counts as LF).
pub fn ensure_source_matches(
    catalog: &MigrationCatalog,
    migrations_directory: &Path,
    migrations: impl IntoIterator<Item = MigrationId>,
) -> Result<(), Error> {
    let mut differences = releases_differences(catalog, migrations_directory);
    for migration in migrations {
        if let Some(difference) = migration_difference(catalog, migrations_directory, migration) {
            differences.push(difference);
        }
    }
    if differences.is_empty() {
        return Ok(());
    }
    Err(Error::refused(format!(
        "the migrations in {} differ from this build ({}); rebuild and run again",
        migrations_directory.display(),
        differences.join("; ")
    )))
}

/// How the on-disk `releases.toml` differs from the catalog's release tree.
fn releases_differences(catalog: &MigrationCatalog, migrations_directory: &Path) -> Vec<String> {
    let file = match ReleasesFile::read(&migrations_directory.join(RELEASES_FILE)) {
        Ok(file) => file,
        Err(error) => return vec![error.problems.join("; ")],
    };
    let mut differences = Vec::new();
    let tree = catalog.tree();
    let built: Vec<(String, Option<String>, Vec<String>)> = tree
        .releases()
        .iter()
        .filter(|release| release.kind == ReleaseKind::Released)
        .map(|release| {
            (
                release.name.to_string(),
                release.parent.map(|parent| parent.to_string()),
                release.migrations.iter().map(ToString::to_string).collect(),
            )
        })
        .collect();
    let on_disk: Vec<(String, Option<String>, Vec<String>)> = file
        .releases
        .iter()
        .map(|release| (release.name.clone(), release.parent.clone(), release.migrations.clone()))
        .collect();
    for release in &on_disk {
        match built.iter().find(|built| built.0 == release.0) {
            None => differences.push(format!("release {} is not in this build", release.0)),
            Some(built) if built != release => differences.push(format!("release {} differs", release.0)),
            Some(_) => {}
        }
    }
    for release in &built {
        if !on_disk.iter().any(|on_disk| on_disk.0 == release.0) {
            differences.push(format!("release {} is missing on disk", release.0));
        }
    }
    if differences.is_empty() && built != on_disk {
        differences.push("the releases are in a different order".to_owned());
    }

    let development = tree.release(tree.development());
    let development_parent = development.parent.map(|parent| parent.to_string()).unwrap_or_default();
    let development_migrations: Vec<String> = development.migrations.iter().map(ToString::to_string).collect();
    if file.development.parent != development_parent || file.development.migrations != development_migrations {
        differences.push("[development] differs".to_owned());
    }

    let built_links: BTreeSet<(String, String)> = catalog
        .satisfies_pairs()
        .map(|(applied, unnecessary)| (applied.to_string(), unnecessary.to_string()))
        .collect();
    let disk_links: BTreeSet<(String, String)> =
        file.satisfies.iter().map(|link| (link.applied_migration.clone(), link.makes_unnecessary.clone())).collect();
    if built_links != disk_links {
        differences.push("the [[satisfies]] links differ".to_owned());
    }
    differences
}

/// How `migration`'s directory on disk differs from the embedded files, if it does.
fn migration_difference(catalog: &MigrationCatalog, migrations_directory: &Path, id: MigrationId) -> Option<String> {
    let path = migrations_directory.join(id.as_str());
    if !path.is_dir() {
        return Some(format!("migration {id} is missing on disk"));
    }
    let loaded = match scan_migration_directory_at(&path).map(|scanned| scanned.load()) {
        Ok(Ok(loaded)) => loaded,
        Ok(Err(error)) => return Some(format!("migration {id} cannot be read: {error}")),
        Err(error) => return Some(format!("migration {id}: {}", error.problems.join("; "))),
    };
    let embedded = catalog.migration(id).files;
    let same_files = [Direction::Up, Direction::Down].into_iter().all(|direction| {
        let on_disk = match direction {
            Direction::Up => &loaded.up,
            Direction::Down => &loaded.down,
        };
        embedded_files(embedded.files(direction)) == loaded_files(on_disk)
    });
    let same_dependencies = embedded
        .depends_on
        .iter()
        .map(|dependency| (dependency.migration.to_owned(), dependency.reason.to_owned()))
        .eq(declared_dependencies(&loaded));
    match (same_files, same_dependencies) {
        (true, true) => None,
        (false, _) => Some(format!("migration {id} has other SQL files on disk")),
        (true, false) => Some(format!("migration {id} has another migration.toml on disk")),
    }
}

/// `(file name, SQL with LF line endings)` for pre, post and abort files in order.
type FileList = Vec<(String, String)>;

fn embedded_files(files: &DirectionFiles) -> FileList {
    files
        .pre
        .iter()
        .chain(files.post)
        .chain(files.abort.iter())
        .map(|file| (file.file_name.to_owned(), sqlx_schema_layout::normalized_sql(file.sql)))
        .collect()
}

fn loaded_files(files: &LoadedDirectionFiles) -> FileList {
    files
        .pre
        .iter()
        .chain(&files.post)
        .chain(files.abort.iter())
        .map(|file| (file.file_name.clone(), sqlx_schema_layout::normalized_sql(&file.sql)))
        .collect()
}

fn declared_dependencies(loaded: &LoadedMigration) -> impl Iterator<Item = (String, String)> + '_ {
    loaded.depends_on.iter().map(|dependency| (dependency.migration.clone(), dependency.reason.clone()))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::catalog::{CatalogDefinition, EmbeddedMigrations};
    use crate::migration::{DeclaredDependency, EmbeddedMigration, SqlFile};
    use crate::release::{ReleaseDefinition, Satisfies};

    const RELEASES_TOML: &str = "# The release tree.\n\
        [[release]]\nname = \"R1\"\nmigrations = [\"r1_a\"]\n\n\
        [[release]]\nname = \"R1p1\"\nparent = \"R1\"\nmigrations = [\"r1p1_fix\"]\n\n\
        [[release]]\nname = \"R2\"\nparent = \"R1\"\nmigrations = [\"r2_fix\"]\n\n\
        [development]\nparent = \"R2\"\nmigrations = [\"dev_b\"]\n\n\
        [[satisfies]]\napplied_migration = \"r1p1_fix\"\nmakes_unnecessary = \"r2_fix\"\n";

    fn catalog() -> MigrationCatalog {
        const fn up(sql: &'static [SqlFile]) -> DirectionFiles {
            DirectionFiles { pre: sql, post: &[], abort: None }
        }
        const fn migration(id: &'static str, sql: &'static [SqlFile]) -> EmbeddedMigration {
            EmbeddedMigration { id, up: up(sql), down: DirectionFiles::EMPTY, depends_on: &[], copy_of: None }
        }
        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration("r1_a", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE a (x int);\n" }]),
            migration("r1p1_fix", &[SqlFile { file_name: "up.pre.sql", sql: "SELECT 1;\n" }]),
            migration("r2_fix", &[SqlFile { file_name: "up.pre.sql", sql: "SELECT 1;\n" }]),
            EmbeddedMigration {
                id: "dev_b",
                up: up(&[SqlFile { file_name: "up.pre.sql", sql: "ALTER TABLE a ADD COLUMN b int;\n" }]),
                down: up(&[SqlFile { file_name: "down.pre.sql", sql: "ALTER TABLE a DROP COLUMN b;\n" }]),
                depends_on: &[DeclaredDependency { migration: "r1_a", reason: "adds a column to a" }],
                copy_of: None,
            },
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["r1_a"]),
            ReleaseDefinition::released("R1p1", Some("R1"), &["r1p1_fix"]),
            ReleaseDefinition::released("R2", Some("R1"), &["r2_fix"]),
            ReleaseDefinition::development("R2", &["dev_b"]),
        ];
        static SATISFIES: &[Satisfies] = &[Satisfies { applied_migration: "r1p1_fix", makes_unnecessary: "r2_fix" }];
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source_directory: "",
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: SATISFIES,
            },
            migration_definitions: &[],
        })
        .unwrap()
    }

    /// The catalog's migrations directory written to a fresh temp directory
    /// (with Windows line endings in one file, which must not matter).
    struct SourceDirectory {
        path: PathBuf,
    }

    impl SourceDirectory {
        fn new(name: &str) -> SourceDirectory {
            let path = std::env::temp_dir().join(format!("sqlx_schema_source_check_{}_{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            let source = SourceDirectory { path };
            source.write("releases.toml", RELEASES_TOML);
            source.write("r1_a/up.pre.sql", "CREATE TABLE a (x int);\r\n");
            source.write("r1p1_fix/up.pre.sql", "SELECT 1;\n");
            source.write("r2_fix/up.pre.sql", "SELECT 1;\n");
            source.write("dev_b/up.pre.sql", "ALTER TABLE a ADD COLUMN b int;\n");
            source.write("dev_b/down.pre.sql", "ALTER TABLE a DROP COLUMN b;\n");
            source.write(
                "dev_b/migration.toml",
                "[[depends_on]]\nmigration = \"r1_a\"\nreason = \"adds a column to a\"\n",
            );
            source
        }

        fn write(&self, relative: &str, text: &str) {
            let path = self.path.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn check(&self, migrations: &[&'static str]) -> Result<(), String> {
            let catalog = catalog();
            ensure_source_matches(&catalog, &self.path, migrations.iter().map(|id| MigrationId::new(id)))
                .map_err(|error| error.to_string())
        }
    }

    impl Drop for SourceDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    const ALL: &[&str] = &["r1_a", "r1p1_fix", "r2_fix", "dev_b"];

    #[test]
    fn matching_source_passes() {
        assert_eq!(SourceDirectory::new("matching").check(ALL), Ok(()));
    }

    #[test]
    fn changed_releases_are_refused() {
        let source = SourceDirectory::new("releases");
        source.write(
            "releases.toml",
            &RELEASES_TOML.replace("migrations = [\"dev_b\"]", "migrations = [\"dev_b\", \"dev_c\"]"),
        );
        let error = source.check(&[]).unwrap_err();
        assert!(error.starts_with("the migrations in "), "{error}");
        assert!(error.ends_with("differ from this build ([development] differs); rebuild and run again"), "{error}");

        source.write(
            "releases.toml",
            &format!("{RELEASES_TOML}\n[[release]]\nname = \"R3\"\nparent = \"R2\"\nmigrations = []\n")
                .replace("[[satisfies]]\napplied_migration = \"r1p1_fix\"\nmakes_unnecessary = \"r2_fix\"\n", ""),
        );
        let error = source.check(&[]).unwrap_err();
        assert!(error.contains("release R3 is not in this build"), "{error}");
        assert!(error.contains("the [[satisfies]] links differ"), "{error}");
    }

    #[test]
    fn changed_migration_files_are_refused() {
        let source = SourceDirectory::new("files");
        source.write("dev_b/up.pre.sql", "ALTER TABLE a ADD COLUMN b bigint;\n");
        source.write("r1_a/up.post.sql", "SELECT 1;\n");
        fs::remove_file(source.path.join("r2_fix/up.pre.sql")).unwrap();
        fs::remove_dir_all(source.path.join("r1p1_fix")).unwrap();
        let error = source.check(ALL).unwrap_err();
        for expected in [
            "migration dev_b has other SQL files on disk",
            "migration r1_a has other SQL files on disk",
            "migration r2_fix has other SQL files on disk",
            "migration r1p1_fix is missing on disk",
        ] {
            assert!(error.contains(expected), "{expected:?} not in {error}");
        }
        // Only the migrations asked about are compared.
        assert_eq!(source.check(&[]), Ok(()));
    }

    #[test]
    fn changed_declared_dependencies_are_refused() {
        let source = SourceDirectory::new("manifest");
        source.write("dev_b/migration.toml", "[[depends_on]]\nmigration = \"r1_a\"\nreason = \"another reason\"\n");
        let error = source.check(&["dev_b"]).unwrap_err();
        assert!(error.contains("migration dev_b has another migration.toml on disk"), "{error}");
    }
}
