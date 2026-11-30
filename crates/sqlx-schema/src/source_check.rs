//! Checking that the migration set on disk is the one this binary was built
//! from.
//!
//! Commands that write to the migration set (`squash accept`, `release
//! accept`, ...) plan with the catalog compiled into the binary but edit the
//! files on disk. When the two differ (new migrations were pulled and not
//! rebuilt, an original was edited, the binary comes from another checkout),
//! the edit would be based on the wrong state, so such commands call
//! [`ensure_source_matches`] first and refuse.

use std::collections::BTreeSet;

use sqlx_schema_layout::{
    LoadedDirectionFiles, MigrationDirectory, MigrationTree, MigrationsLayout, Problems, Settings,
};

use sqlx_schema_layout::code::CodeDirectory;

use crate::catalog::MigrationCatalog;
use crate::error::Error;
use crate::migration::{Direction, DirectionFiles, MigrationId};
use crate::release::ReleaseKind;

/// Refuse unless the migration set in `layout` matches the build: its
/// settings file describes exactly the catalog's releases, development,
/// links, copies, dependencies and checksums; its folders hold exactly the
/// catalog's migrations, release by release in the same order; and each of
/// `migrations` has the same SQL files on disk as embedded (CRLF counts as LF).
pub fn ensure_source_matches(
    catalog: &MigrationCatalog,
    layout: &MigrationsLayout,
    migrations: impl IntoIterator<Item = MigrationId>,
) -> Result<(), Error> {
    let directory = layout.crate_directory.clone();
    let differs = |differences| Error::SourceDiffers { directory: directory.clone(), differences };
    let settings = Settings::read(&layout.settings_path()).map_err(|error| differs(error.problems))?;
    let mut differences = settings_differences(catalog, layout, &settings);
    if !differences.is_empty() {
        return Err(differs(differences));
    }
    let tree = layout.scan(&settings).map_err(|error| differs(error.problems))?;
    differences.extend(folder_differences(catalog, &tree));
    differences.extend(code_differences(catalog, layout));
    for migration in migrations {
        if let Some(difference) = migration_difference(catalog, &tree, migration) {
            differences.push(difference);
        }
    }
    differences.into_result((), differs)
}

/// How the settings file on disk differs from the build.
fn settings_differences(catalog: &MigrationCatalog, layout: &MigrationsLayout, settings: &Settings) -> Problems {
    let mut differences = Problems::new();
    if settings.naming != layout.naming {
        differences.push(format!("the naming scheme is {} on disk", settings.naming.as_str()));
    }
    if settings.released_directory != layout.released_directory
        || settings.development_directory != layout.development_directory
    {
        differences.push("the folder names differ".to_owned());
    }
    let tree = catalog.tree();
    let built: Vec<(String, Option<String>)> = tree
        .releases()
        .iter()
        .filter(|release| release.kind == ReleaseKind::Released)
        .map(|release| (release.name.to_string(), release.parent.map(|parent| parent.to_string())))
        .collect();
    let on_disk: Vec<(String, Option<String>)> =
        settings.releases.iter().map(|release| (release.name.clone(), release.parent.clone())).collect();
    for release in &on_disk {
        match built.iter().find(|built| built.0 == release.0) {
            None => differences.push(format!("release {} is not in this build", release.0)),
            Some(built) if built != release => differences.push(format!("release {} has another parent", release.0)),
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
    let development_parent = tree.release(tree.development()).parent.map(|parent| parent.to_string());
    if settings.development_parent != development_parent {
        differences.push("the development parent differs".to_owned());
    }

    let built_links: BTreeSet<(String, String)> = catalog
        .satisfies_pairs()
        .map(|(applied, unnecessary)| (applied.to_string(), unnecessary.to_string()))
        .collect();
    let disk_links: BTreeSet<(String, String)> = settings
        .satisfies
        .iter()
        .map(|link| (link.applied_migration.clone(), link.makes_unnecessary.clone()))
        .collect();
    if built_links != disk_links {
        differences.push("the [satisfies] links differ".to_owned());
    }
    let built_copies: BTreeSet<(&str, &str)> = catalog
        .migrations()
        .iter()
        .filter_map(|migration| migration.files.copy_of.map(|original| (migration.id.as_str(), original)))
        .collect();
    let disk_copies: BTreeSet<(&str, &str)> =
        settings.copies.iter().map(|entry| (entry.copy.as_str(), entry.original.as_str())).collect();
    if built_copies != disk_copies {
        differences.push("the [copies] differ".to_owned());
    }
    let built_dependencies: BTreeSet<(&str, &str, &str)> = catalog
        .migrations()
        .iter()
        .flat_map(|migration| {
            migration
                .files
                .depends_on
                .iter()
                .map(|dependency| (migration.id.as_str(), dependency.migration, dependency.reason))
        })
        .collect();
    let disk_dependencies: BTreeSet<(&str, &str, &str)> = settings
        .dependencies
        .iter()
        .flat_map(|entry| {
            entry
                .depends_on
                .iter()
                .map(|dependency| (entry.migration.as_str(), dependency.migration.as_str(), dependency.reason.as_str()))
        })
        .collect();
    if built_dependencies != disk_dependencies {
        differences.push("the declared [dependencies] differ".to_owned());
    }
    let describe = |migration: &str, replaced: String, squash: Option<&str>, checksum: Option<&str>| {
        format!("{migration}: {replaced} squash={squash:?} checksum={checksum:?}")
    };
    let built_squashes: BTreeSet<String> = catalog
        .squash_records()
        .map(|record| {
            let replaced = match record.replaced {
                crate::release::ReplacedSet::Hash(hash) => hash.to_owned(),
                crate::release::ReplacedSet::Migrations(entries) => entries
                    .iter()
                    .map(|entry| format!("{}={}", entry.migration, entry.checksum))
                    .collect::<Vec<_>>()
                    .join(","),
            };
            describe(record.migration, replaced, record.squash, record.checksum)
        })
        .collect();
    let disk_squashes: BTreeSet<String> = settings
        .squashed
        .iter()
        .map(|record| {
            let replaced = match &record.replaced {
                sqlx_schema_layout::ReplacedMigrations::Hash(hash) => hash.clone(),
                sqlx_schema_layout::ReplacedMigrations::Migrations(entries) => entries
                    .iter()
                    .map(|entry| format!("{}={}", entry.migration, entry.checksum))
                    .collect::<Vec<_>>()
                    .join(","),
            };
            describe(&record.migration, replaced, record.squash.as_deref(), record.checksum.as_deref())
        })
        .collect();
    if built_squashes != disk_squashes {
        differences.push("the [squashed] records differ".to_owned());
    }
    differences.extend(checksum_differences(catalog, settings));
    differences
}

/// How the checksums on disk differ from the build's released migrations.
/// A build made with recorded checksums has one for each.
fn checksum_differences(catalog: &MigrationCatalog, settings: &Settings) -> Problems {
    let mut differences = Problems::new();
    for entry in settings.checksums() {
        let built = catalog
            .find_migration(&entry.migration)
            .filter(|migration| catalog.tree().release(migration.release).kind == ReleaseKind::Released);
        match built {
            Some(migration) if migration.checksum.to_hex() == entry.checksum => {}
            Some(_) => differences.push(format!("the checksum of {} differs", entry.migration)),
            None => differences
                .push(format!("a checksum is recorded for {}, which this build has not released", entry.migration)),
        }
    }
    if catalog.checksums_recorded() {
        for migration in catalog.migrations() {
            let released = catalog.tree().release(migration.release).kind == ReleaseKind::Released;
            if released && !settings.checksums().any(|entry| entry.migration == migration.id.as_str()) {
                differences.push(format!("no checksum is recorded for {}", migration.id));
            }
        }
    }
    differences
}

/// How the folders on disk differ from the build's releases.
fn folder_differences(catalog: &MigrationCatalog, tree: &MigrationTree) -> Problems {
    let mut differences = Problems::new();
    let ids = |migrations: &[MigrationDirectory]| -> Vec<String> {
        migrations.iter().map(|migration| migration.migration_id.clone()).collect()
    };
    let built_ids = |name: &str| -> Vec<String> {
        catalog
            .tree()
            .find(name)
            .map(|release| release.migrations.iter().map(ToString::to_string).collect())
            .unwrap_or_default()
    };
    for release in &tree.releases {
        if ids(&release.migrations) != built_ids(&release.name) {
            differences.push(format!("the migrations of release {} differ", release.name));
        }
    }
    if ids(&tree.development) != built_ids(crate::release::DEVELOPMENT_RELEASE) {
        differences.push("the development migrations differ".to_owned());
    }
    differences
}

/// Which migrations' Rust code on disk (`src/migrations/m<id>.rs` or
/// `m<id>/`) differs from the code this binary was built with, which the
/// checksum covers. A backport copy without a code file of its own runs its
/// original's, as the catalog resolves it.
fn code_differences(catalog: &MigrationCatalog, layout: &MigrationsLayout) -> Problems {
    let code = CodeDirectory::in_crate(&layout.crate_directory);
    let mut differences = Problems::new();
    for migration in catalog.migrations() {
        // A definition written by hand (not by `catalog!`) has code without
        // its text: there is nothing to compare.
        if migration.has_code() && migration.definition.code_source.is_none() {
            continue;
        }
        let (code_id, on_disk) = match code_on_disk(catalog, &code, migration) {
            Ok(found) => found,
            Err((path, error)) => {
                differences.push(format!(
                    "the code of {} cannot be read: {}: {error}",
                    migration.id,
                    layout.relative(&path)
                ));
                continue;
            }
        };
        let on_disk = on_disk.map(|text| sqlx_schema_layout::normalized_sql(&text));
        if on_disk != migration.definition.code_source.map(sqlx_schema_layout::normalized_sql) {
            let place =
                code.code_of(code_id).map_or_else(|| "its code file is gone".to_owned(), |path| layout.relative(&path));
            differences.push(format!("the code of {} differs ({place})", migration.id));
        }
    }
    differences
}

/// The id whose code file `migration` runs (its own, else the nearest
/// original's along `[copies]`, bounded like the catalog's lookup so a cycle
/// ends) and that code's text, if any.
fn code_on_disk(
    catalog: &MigrationCatalog,
    code: &CodeDirectory,
    migration: &crate::migration::Migration,
) -> Result<(&'static str, Option<String>), (std::path::PathBuf, std::io::Error)> {
    let mut current = migration.files;
    for _ in 0..=catalog.migrations().len() {
        if let Some(text) = code.code_source(current.id)? {
            return Ok((current.id, Some(text)));
        }
        match current.copy_of.and_then(|original| catalog.find_migration(original)) {
            Some(original) => current = original.files,
            None => break,
        }
    }
    Ok((migration.files.id, None))
}

/// How `migration`'s directory on disk differs from the embedded files, if it does.
fn migration_difference(catalog: &MigrationCatalog, tree: &MigrationTree, id: MigrationId) -> Option<String> {
    let Some((_, directory)) = tree.find(id.as_str()) else {
        return Some(format!("migration {id} is missing on disk"));
    };
    let loaded = match directory.load() {
        Ok(loaded) => loaded,
        Err(error) => return Some(format!("migration {id} cannot be read: {error}")),
    };
    let embedded = catalog.migration(id).files;
    let same_files = [Direction::Up, Direction::Down].into_iter().all(|direction| {
        let on_disk = match direction {
            Direction::Up => &loaded.up,
            Direction::Down => &loaded.down,
        };
        embedded_files(embedded.files(direction)) == loaded_files(on_disk)
    });
    (!same_files).then(|| format!("migration {id} has other SQL files on disk"))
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::catalog::{CatalogDefinition, EmbeddedMigrations};
    use crate::migration::{DeclaredDependency, EmbeddedMigration, SqlFile};
    use crate::release::{ReleaseDefinition, Satisfies};

    const SETTINGS: &str = "# The release tree.\n\
        [releases.R1]\n\
        [releases.R1p1]\nparent = \"R1\"\n\
        [releases.R2]\nparent = \"R1\"\n\
        [development]\nparent = \"R2\"\n\
        [dependencies]\n0004_b = [{ on = \"0001_a\", reason = \"adds a column to a\" }]\n\
        [satisfies]\n0003_fix = \"0002_fix\"\n";

    fn catalog() -> MigrationCatalog {
        catalog_with(&[])
    }

    fn catalog_with(definitions: &'static [crate::migration::MigrationDefinition]) -> MigrationCatalog {
        const fn up(sql: &'static [SqlFile]) -> DirectionFiles {
            DirectionFiles { pre: sql, post: &[], abort: None }
        }
        const fn migration(id: &'static str, sql: &'static [SqlFile]) -> EmbeddedMigration {
            EmbeddedMigration { id, up: up(sql), down: DirectionFiles::EMPTY, depends_on: &[], copy_of: None }
        }
        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration("0001_a", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE a (x int);\n" }]),
            migration("0002_fix", &[SqlFile { file_name: "up.pre.sql", sql: "SELECT 1;\n" }]),
            migration("0003_fix", &[SqlFile { file_name: "up.pre.sql", sql: "SELECT 1;\n" }]),
            EmbeddedMigration {
                id: "0004_b",
                up: up(&[SqlFile { file_name: "up.pre.sql", sql: "ALTER TABLE a ADD COLUMN b int;\n" }]),
                down: up(&[SqlFile { file_name: "down.pre.sql", sql: "ALTER TABLE a DROP COLUMN b;\n" }]),
                depends_on: &[DeclaredDependency { migration: "0001_a", reason: "adds a column to a" }],
                copy_of: None,
            },
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["0001_a"]),
            ReleaseDefinition::released("R1p1", Some("R1"), &["0002_fix"]),
            ReleaseDefinition::released("R2", Some("R1"), &["0003_fix"]),
            ReleaseDefinition::development("R2", &["0004_b"]),
        ];
        static SATISFIES: &[Satisfies] = &[Satisfies { applied_migration: "0002_fix", makes_unnecessary: "0003_fix" }];
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: SATISFIES,
                released_checksums: None,
                squashed: &[],
            },
            migration_definitions: definitions,
        })
        .unwrap()
    }

    /// The catalog's migration set written to a fresh temp directory (with
    /// Windows line endings in one file, which must not matter).
    struct SourceDirectory {
        path: PathBuf,
    }

    impl SourceDirectory {
        fn new(name: &str) -> SourceDirectory {
            let path = std::env::temp_dir().join(format!("sqlx_schema_source_check_{}_{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            let source = SourceDirectory { path };
            source.write("sqlx-schema.toml", SETTINGS);
            source.write("migrations/rel/R1/0001_a/up.pre.sql", "CREATE TABLE a (x int);\r\n");
            source.write("migrations/rel/R1p1/0002_fix/up.pre.sql", "SELECT 1;\n");
            source.write("migrations/rel/R2/0003_fix/up.pre.sql", "SELECT 1;\n");
            source.write("migrations/dev/0004_b/up.pre.sql", "ALTER TABLE a ADD COLUMN b int;\n");
            source.write("migrations/dev/0004_b/down.pre.sql", "ALTER TABLE a DROP COLUMN b;\n");
            source
        }

        fn write(&self, relative: &str, text: &str) {
            let path = self.path.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn check(&self, migrations: &[&'static str]) -> Result<(), String> {
            self.check_with(&catalog(), migrations)
        }

        fn check_with(&self, catalog: &MigrationCatalog, migrations: &[&'static str]) -> Result<(), String> {
            let (layout, _) = MigrationsLayout::locate(&self.path).map_err(|error| error.to_string())?;
            ensure_source_matches(catalog, &layout, migrations.iter().map(|id| MigrationId::new(id)))
                .map_err(|error| error.to_string())
        }
    }

    impl Drop for SourceDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    const ALL: &[&str] = &["0001_a", "0002_fix", "0003_fix", "0004_b"];

    #[test]
    fn matching_source_passes() {
        assert_eq!(SourceDirectory::new("matching").check(ALL), Ok(()));
    }

    #[test]
    fn recorded_checksums_must_match_the_build() {
        let source = SourceDirectory::new("checksums");
        let catalog = catalog();
        let checksum_of = |id: &str| catalog.find_migration(id).unwrap().checksum.to_hex();
        let with_checksums = |first: &str| {
            SETTINGS
                .replace("[releases.R1]\n", &format!("[releases.R1]\nchecksums = {{ 0001_a = \"{first}\" }}\n"))
                .replace(
                    "[releases.R2]\n",
                    &format!("[releases.R2]\nchecksums = {{ 0004_b = \"{}\" }}\n", checksum_of("0004_b")),
                )
        };
        source.write("sqlx-schema.toml", &with_checksums(&checksum_of("0001_a")));
        let error = source.check(&[]).unwrap_err();
        assert!(error.contains("(a checksum is recorded for 0004_b, which this build has not released)"), "{error}");

        source.write("sqlx-schema.toml", &with_checksums(&"0".repeat(64)));
        let error = source.check(&[]).unwrap_err();
        assert!(error.contains("the checksum of 0001_a differs"), "{error}");
    }

    #[test]
    fn changed_settings_are_refused() {
        let source = SourceDirectory::new("settings");
        source.write(
            "sqlx-schema.toml",
            &SETTINGS.replace("[development]\nparent = \"R2\"", "[development]\nparent = \"R1p1\""),
        );
        let error = source.check(&[]).unwrap_err();
        assert!(error.starts_with("the migrations in "), "{error}");
        assert!(
            error.ends_with("differ from this build (the development parent differs); rebuild and run again"),
            "{error}"
        );

        source.write(
            "sqlx-schema.toml",
            &format!("{SETTINGS}[copies]\n0003_fix = \"0002_fix\"\n")
                .replace("[development]", "[releases.R3]\nparent = \"R2\"\n[development]")
                .replace("[satisfies]\n0003_fix = \"0002_fix\"\n", "")
                .replace("adds a column to a", "another reason"),
        );
        let error = source.check(&[]).unwrap_err();
        for expected in [
            "release R3 is not in this build",
            "the [satisfies] links differ",
            "the [copies] differ",
            "the declared [dependencies] differ",
        ] {
            assert!(error.contains(expected), "{expected:?} not in {error}");
        }
    }

    #[test]
    fn changed_folders_are_refused() {
        let source = SourceDirectory::new("folders");
        source.write("migrations/dev/0005_c/up.pre.sql", "SELECT 1;\n");
        fs::rename(source.path.join("migrations/rel/R2/0003_fix"), source.path.join("migrations/rel/R1/0003_fix"))
            .unwrap();
        let error = source.check(&[]).unwrap_err();
        for expected in [
            "the migrations of release R1 differ",
            "the migrations of release R2 differ",
            "the development migrations differ",
        ] {
            assert!(error.contains(expected), "{expected:?} not in {error}");
        }
    }

    #[test]
    fn changed_migration_files_are_refused() {
        let source = SourceDirectory::new("files");
        source.write("migrations/dev/0004_b/up.pre.sql", "ALTER TABLE a ADD COLUMN b bigint;\n");
        source.write("migrations/rel/R1/0001_a/up.post.sql", "SELECT 1;\n");
        fs::remove_file(source.path.join("migrations/rel/R2/0003_fix/up.pre.sql")).unwrap();
        let error = source.check(ALL).unwrap_err();
        for expected in [
            "migration 0004_b has other SQL files on disk",
            "migration 0001_a has other SQL files on disk",
            "migration 0003_fix has other SQL files on disk",
        ] {
            assert!(error.contains(expected), "{expected:?} not in {error}");
        }
        // Only the migrations asked about are compared.
        assert_eq!(source.check(&[]), Ok(()));
    }

    #[test]
    fn code_on_disk_is_compared_with_the_code_catalog_embedded() {
        use crate::migration::MigrationDefinition;
        use crate::steps::Steps;

        let source = SourceDirectory::new("code");
        // As catalog! embeds it: the code's text is part of the build.
        static EMBEDDED: &[MigrationDefinition] =
            &[MigrationDefinition { code_source: Some("// b\n"), ..MigrationDefinition::defaults("0004_b") }];
        let embedded = catalog_with(EMBEDDED);
        source.write("src/migrations/m0004_b.rs", "// b\n");
        assert_eq!(source.check_with(&embedded, &[]), Ok(()));
        source.write("src/migrations/m0004_b.rs", "// edited\n");
        let error = source.check_with(&embedded, &[]).unwrap_err();
        assert!(error.contains("the code of 0004_b differs (src/migrations/m0004_b.rs)"), "{error}");
        fs::remove_file(source.path.join("src/migrations/m0004_b.rs")).unwrap();
        source.write("src/migrations/m0004_b/mod.rs", "// b\n");
        let error = source.check_with(&embedded, &[]).unwrap_err();
        assert!(error.contains("(src/migrations/m0004_b)"), "the folder it found: {error}");

        // A definition written by hand: the build has code but not its text.
        static HAND_WRITTEN: &[MigrationDefinition] = &[MigrationDefinition {
            code: Some(|| Box::new(Steps::new(&[], &[]))),
            ..MigrationDefinition::defaults("0004_b")
        }];
        assert_eq!(source.check_with(&catalog_with(HAND_WRITTEN), &[]), Ok(()));
    }
}
