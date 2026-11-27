//! Helpers for squash tests: a scratch copy of the example's migrations
//! directory (so `squash accept` never changes the checked-in example) and
//! a catalog built at run time from such a directory (to check what accept
//! wrote).

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use sqlx_schema::layout::{LoadedDirectionFiles, LoadedSqlFile, ReleasesFile, scan_migrations_directory};
use sqlx_schema::{
    CatalogDefinition, DeclaredDependency, DirectionFiles, EmbeddedMigration, EmbeddedMigrations, MigrationCatalog,
    ReleaseDefinition, Satisfies, SqlFile,
};
use sqlx_schema_example::{EMBEDDED_MIGRATIONS, MIGRATION_DEFINITIONS};

/// A copy of the example's migrations directory under the test target
/// directory, recreated by [`MigrationsCopy::new`].
pub struct MigrationsCopy {
    path: PathBuf,
}

impl MigrationsCopy {
    /// Copy the example's migrations to `<target>/tmp/<name>/migrations`.
    pub fn new(name: &str) -> MigrationsCopy {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&root);
        let path = root.join("migrations");
        copy_directory(Path::new(EMBEDDED_MIGRATIONS.source_directory), &path);
        MigrationsCopy { path }
    }

    /// The copied migrations directory.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The directory as a command-line argument.
    pub fn argument(&self) -> &str {
        self.path.to_str().expect("the target directory path is UTF-8")
    }

    /// The text of the copy's `releases.toml`.
    pub fn releases_text(&self) -> String {
        fs::read_to_string(self.path.join("releases.toml")).unwrap()
    }

    /// The catalog the example would have if it were built from this copy
    /// now, with the example's migration definitions.
    pub fn catalog(&self) -> MigrationCatalog {
        catalog_from_directory(&self.path)
    }
}

fn copy_directory(source: &Path, target: &Path) {
    fs::create_dir_all(target).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target_path = target.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_directory(&entry.path(), &target_path);
        } else {
            fs::copy(entry.path(), target_path).unwrap();
        }
    }
}

/// What `embed_migrations!` would produce for `directory`, built at run
/// time. Strings are leaked to `'static`, which is fine in a test.
fn catalog_from_directory(directory: &Path) -> MigrationCatalog {
    let leak = |text: &str| -> &'static str { Box::leak(text.to_owned().into_boxed_str()) };
    let leak_file = |file: &LoadedSqlFile| SqlFile { file_name: leak(&file.file_name), sql: leak(&file.sql) };
    let leak_direction = |files: &LoadedDirectionFiles| DirectionFiles {
        pre: Box::leak(files.pre.iter().map(leak_file).collect::<Vec<_>>().into_boxed_slice()),
        post: Box::leak(files.post.iter().map(leak_file).collect::<Vec<_>>().into_boxed_slice()),
        abort: files.abort.as_ref().map(leak_file),
    };
    let migrations: Vec<EmbeddedMigration> = scan_migrations_directory(directory)
        .unwrap()
        .iter()
        .map(|scanned| {
            let loaded = scanned.load().unwrap();
            EmbeddedMigration {
                id: leak(&loaded.migration_id),
                up: leak_direction(&loaded.up),
                down: leak_direction(&loaded.down),
                depends_on: Box::leak(
                    loaded
                        .depends_on
                        .iter()
                        .map(|dependency| DeclaredDependency {
                            migration: leak(&dependency.migration),
                            reason: leak(&dependency.reason),
                        })
                        .collect::<Vec<_>>()
                        .into_boxed_slice(),
                ),
                copy_of: loaded.copy_of.as_deref().map(leak),
            }
        })
        .collect();

    let releases_file = ReleasesFile::read(&directory.join("releases.toml")).unwrap();
    let leak_ids = |ids: &[String]| -> &'static [&'static str] {
        Box::leak(ids.iter().map(|id| leak(id)).collect::<Vec<_>>().into_boxed_slice())
    };
    let mut releases: Vec<ReleaseDefinition> = releases_file
        .releases
        .iter()
        .map(|release| {
            ReleaseDefinition::released(
                leak(&release.name),
                release.parent.as_deref().map(leak),
                leak_ids(&release.migrations),
            )
        })
        .collect();
    let development = &releases_file.development;
    releases.push(ReleaseDefinition::development(leak(&development.parent), leak_ids(&development.migrations)));
    let satisfies: Vec<Satisfies> = releases_file
        .satisfies
        .iter()
        .map(|entry| Satisfies {
            applied_migration: leak(&entry.applied_migration),
            makes_unnecessary: leak(&entry.makes_unnecessary),
        })
        .collect();

    MigrationCatalog::build(CatalogDefinition {
        embedded: EmbeddedMigrations {
            source_directory: leak(directory.to_str().unwrap()),
            migrations: Box::leak(migrations.into_boxed_slice()),
            releases: Box::leak(releases.into_boxed_slice()),
            satisfies: Box::leak(satisfies.into_boxed_slice()),
        },
        migration_definitions: MIGRATION_DEFINITIONS,
    })
    .unwrap()
}
