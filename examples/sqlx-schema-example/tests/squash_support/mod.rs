//! Helpers for squash and release tests: a scratch copy of the example's
//! migration set (so `squash accept` never changes the checked-in example)
//! and a catalog built at run time from such a copy (to check what accept
//! wrote).

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use sqlx_schema::layout::{
    LoadedDirectionFiles, LoadedSqlFile, MigrationsLayout, ReplacedMigrations, SchemaFileFormat,
};
use sqlx_schema::schema::SchemaFormat;
use sqlx_schema::{
    CatalogDefinition, DeclaredDependency, DirectionFiles, EmbeddedMigration, EmbeddedMigrations, EmbeddedSource,
    ExpectedSchema, MigrationCatalog, ReleaseDefinition, ReleasedChecksum, ReplacedSet, Satisfies, SqlFile, Squashed,
};
use sqlx_schema_example::{EMBEDDED_MIGRATIONS, MIGRATION_DEFINITIONS};

/// A copy of the example's migration set (its settings file and migrations
/// folder) under the test target directory, recreated by
/// [`MigrationsCopy::new`].
pub struct MigrationsCopy {
    layout: MigrationsLayout,
}

impl MigrationsCopy {
    /// Copy the example's migration set and its code (`src/migrations/`) to `<target>/tmp/<name>/`.
    pub fn new(name: &str) -> MigrationsCopy {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&root);
        let source = EMBEDDED_MIGRATIONS.source.expect("embed_migrations! records where the files are").layout();
        let layout = source.in_directory(&root);
        fs::create_dir_all(&root).unwrap();
        fs::copy(source.settings_path(), layout.settings_path()).unwrap();
        copy_directory(&source.migrations_path(), &layout.migrations_path());
        // The migrations' code, which the source check compares too.
        let code = |crate_directory: &Path| crate_directory.join("src").join("migrations");
        copy_directory(&code(&source.crate_directory), &code(&layout.crate_directory));
        MigrationsCopy { layout }
    }

    /// The copy's crate directory (holding the settings file and the migrations folder).
    pub fn path(&self) -> &Path {
        &self.layout.crate_directory
    }

    /// The copy's layout.
    pub fn layout(&self) -> &MigrationsLayout {
        &self.layout
    }

    /// The copy's crate directory as a command-line argument (`--source-directory`).
    pub fn argument(&self) -> &str {
        self.path().to_str().expect("the target directory path is UTF-8")
    }

    /// The text of the copy's settings file.
    pub fn settings_text(&self) -> String {
        fs::read_to_string(self.layout.settings_path()).unwrap()
    }

    /// The folder of release `name`'s migrations in the copy.
    pub fn release_folder(&self, name: &str) -> PathBuf {
        self.layout.release_path(name)
    }

    /// The development folder of the copy.
    pub fn development_folder(&self) -> PathBuf {
        self.layout.development_path()
    }

    /// The proposals folder of the copy.
    pub fn proposals_folder(&self) -> PathBuf {
        self.layout.proposals_path()
    }

    /// The catalog the example would have if it were built from this copy
    /// now, with the example's migration definitions.
    pub fn catalog(&self) -> MigrationCatalog {
        catalog_from_directory(self.path(), &[])
    }

    /// Like [`MigrationsCopy::catalog`], with `extra` definitions too (e.g.
    /// of migrations a squash merged, whose code file is not compiled).
    pub fn catalog_with(&self, extra: &[sqlx_schema::MigrationDefinition]) -> MigrationCatalog {
        catalog_from_directory(self.path(), extra)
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

/// The catalog of the migration set in `crate_directory`, as
/// [`MigrationsCopy::catalog`] builds it.
pub fn catalog_of(crate_directory: &Path) -> MigrationCatalog {
    catalog_from_directory(crate_directory, &[])
}

/// What `embed_migrations!` would produce for the migration set in
/// `crate_directory`, built at run time. Strings are leaked to `'static`,
/// which is fine in a test.
fn catalog_from_directory(crate_directory: &Path, extra: &[sqlx_schema::MigrationDefinition]) -> MigrationCatalog {
    let leak = |text: &str| -> &'static str { Box::leak(text.to_owned().into_boxed_str()) };
    let leak_file = |file: &LoadedSqlFile| SqlFile { file_name: leak(&file.file_name), sql: leak(&file.sql) };
    let leak_direction = |files: &LoadedDirectionFiles| DirectionFiles {
        pre: Box::leak(files.pre.iter().map(leak_file).collect::<Vec<_>>().into_boxed_slice()),
        post: Box::leak(files.post.iter().map(leak_file).collect::<Vec<_>>().into_boxed_slice()),
        abort: files.abort.as_ref().map(leak_file),
    };
    let (layout, settings) = MigrationsLayout::locate(crate_directory).unwrap();
    let tree = layout.scan(&settings).unwrap();
    let migrations: Vec<EmbeddedMigration> = tree
        .migrations()
        .map(|(_, scanned)| {
            let loaded = scanned.load().unwrap();
            let id = loaded.migration_id.as_str();
            EmbeddedMigration {
                id: leak(id),
                up: leak_direction(&loaded.up),
                down: leak_direction(&loaded.down),
                depends_on: Box::leak(
                    settings
                        .dependencies_of(id)
                        .iter()
                        .map(|dependency| DeclaredDependency {
                            migration: leak(&dependency.migration),
                            reason: leak(&dependency.reason),
                        })
                        .collect::<Vec<_>>()
                        .into_boxed_slice(),
                ),
                copy_of: settings.original_of(id).map(leak),
            }
        })
        .collect();

    let leak_ids = |ids: Vec<&str>| -> &'static [&'static str] {
        Box::leak(ids.into_iter().map(leak).collect::<Vec<_>>().into_boxed_slice())
    };
    let mut releases: Vec<ReleaseDefinition> = settings
        .releases
        .iter()
        .zip(&tree.releases)
        .map(|(release, folder)| {
            let definition = ReleaseDefinition::released(
                leak(&release.name),
                release.parent.as_deref().map(leak),
                leak_ids(folder.migrations.iter().map(|migration| migration.migration_id.as_str()).collect()),
            );
            match &folder.expected_schema {
                None => definition,
                Some(files) => definition.with_expected_schema(ExpectedSchema {
                    format: match files.schema.1 {
                        SchemaFileFormat::Json => SchemaFormat::Json,
                        SchemaFileFormat::Yaml => SchemaFormat::Yaml,
                    },
                    text: leak(&fs::read_to_string(&files.schema.0).unwrap()),
                    sql: files.sql.as_ref().map(|path| leak(&fs::read_to_string(path).unwrap())),
                }),
            }
        })
        .collect();
    let development = leak_ids(tree.development.iter().map(|migration| migration.migration_id.as_str()).collect());
    releases.push(match settings.development_parent.as_deref() {
        Some(parent) => ReleaseDefinition::development(leak(parent), development),
        None => ReleaseDefinition::first_development(development),
    });
    let satisfies: Vec<Satisfies> = settings
        .satisfies
        .iter()
        .map(|entry| Satisfies {
            applied_migration: leak(&entry.applied_migration),
            makes_unnecessary: leak(&entry.makes_unnecessary),
        })
        .collect();

    // As embed_migrations! does: the catalog then checks every recorded
    // checksum, also the ones accept just wrote.
    let checksums: Vec<ReleasedChecksum> = settings
        .checksums()
        .map(|entry| ReleasedChecksum { migration: leak(&entry.migration), checksum: leak(&entry.checksum) })
        .collect();

    let squashed: Vec<Squashed> = settings
        .squashed
        .iter()
        .map(|record| Squashed {
            migration: leak(&record.migration),
            replaced: match &record.replaced {
                ReplacedMigrations::Hash(hash) => ReplacedSet::Hash(leak(hash)),
                ReplacedMigrations::Migrations(entries) => ReplacedSet::Migrations(Box::leak(
                    entries
                        .iter()
                        .map(|entry| ReleasedChecksum {
                            migration: leak(&entry.migration),
                            checksum: leak(&entry.checksum),
                        })
                        .collect::<Vec<_>>()
                        .into_boxed_slice(),
                )),
            },
            squash: record.squash.as_deref().map(leak),
            checksum: record.checksum.as_deref().map(leak),
        })
        .collect();

    MigrationCatalog::build(CatalogDefinition {
        embedded: EmbeddedMigrations {
            // The copy's files, so commands run with this catalog change the copy.
            source: EMBEDDED_MIGRATIONS
                .source
                .map(|source| EmbeddedSource { crate_directory: leak(crate_directory.to_str().unwrap()), ..source }),
            migrations: Box::leak(migrations.into_boxed_slice()),
            releases: Box::leak(releases.into_boxed_slice()),
            satisfies: Box::leak(satisfies.into_boxed_slice()),
            released_checksums: Some(Box::leak(checksums.into_boxed_slice())),
            squashed: Box::leak(squashed.into_boxed_slice()),
        },
        // Definitions of migrations the copy no longer has (retired) are dropped,
        // as their code files would be.
        migration_definitions: Box::leak(
            MIGRATION_DEFINITIONS
                .iter()
                .chain(extra)
                .filter(|definition| tree.find(definition.id).is_some())
                .copied()
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        ),
    })
    .unwrap()
}
