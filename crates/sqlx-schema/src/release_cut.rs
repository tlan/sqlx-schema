//! Cutting a release: the development migrations become a release, the last
//! step on the main line before branching for it.
//!
//! `release cut R4` moves every migration of `dev/` into `rel/R4/` under the
//! same id, records R4 (with the checksum of each migration) in the settings
//! file and moves development onto it. Nothing is renamed, so a database
//! that ran the development migrations (a lab, say) is at R4 afterwards.
//! Before the first release, the cut release is the root. The schema the
//! verification built for the development migrations is written to the
//! release's folder as its expected schema (`schema.json` or `schema.yaml`,
//! and `schema.sql` when the settings file asks for it).

use std::fs;
use std::path::PathBuf;

use sqlx_schema_layout::{
    ChecksumEntry, MigrationsLayout, NewRelease, RecordKind, ReplacedMigrations, SchemaFileFormat, SchemaSettings,
    Settings, SettingsEditor, SquashRecord,
};

use crate::catalog::MigrationCatalog;
use crate::error::{Error, FileContext};
use crate::file_changes::FileChanges;
use crate::schema::{DatabaseSchema, SchemaFormat};

/// The expected schema files of `release` for `built` (the schema a fresh
/// build of the release has), as the settings file's `[schema]` asks:
/// limited to its schemas, as JSON or YAML, and as SQL for review.
pub(crate) fn expected_schema_files(
    layout: &MigrationsLayout,
    release: &str,
    settings: &SchemaSettings,
    built: &DatabaseSchema,
) -> Result<Vec<(PathBuf, String)>, Error> {
    let schema = if settings.schemas.is_empty() { built.clone() } else { built.restricted_to(&settings.schemas) };
    let format = match settings.format {
        SchemaFileFormat::Json => SchemaFormat::Json,
        SchemaFileFormat::Yaml => SchemaFormat::Yaml,
    };
    let text = |format| schema.to_text(format).map_err(|error| Error::refused(error.to_string()));
    let mut files = vec![(layout.expected_schema_path(release, settings.format), text(format)?)];
    if settings.sql {
        files.push((layout.schema_sql_path(release), text(SchemaFormat::Sql)?));
    }
    Ok(files)
}

/// A release cut, planned and checked before anything changes.
#[derive(Debug)]
pub struct ReleaseCut {
    layout: MigrationsLayout,
    release_name: String,
    parent: Option<String>,
    migrations: Vec<String>,
    new_settings_text: String,
    schema_settings: SchemaSettings,
}

/// What [`ReleaseCut::apply`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CutRelease {
    /// The new release.
    pub release_name: String,
    /// The release it builds on; `None` for the first release.
    pub parent: Option<String>,
    /// Its migrations, moved from the development folder, in run order.
    pub migrations: Vec<String>,
    /// The expected schema files written (relative to the crate).
    pub schema_files: Vec<String>,
}

impl ReleaseCut {
    /// Plan cutting the development migrations of `catalog` (the build) as
    /// release `release_name` in the migration set of `layout`, keeping the
    /// records of what squashed development migrations replaced as
    /// `squash_records` says: `Hash` turns named records into one fingerprint
    /// (so nothing about development work is readable in the release),
    /// `HashAndIds` keeps them as they are, `None` drops them. Refuses a name
    /// that exists or is not a portable folder name, a development release
    /// without migrations, and files on disk that differ from the build (the
    /// checksums recorded are the build's).
    pub fn plan(
        catalog: &MigrationCatalog,
        layout: &MigrationsLayout,
        release_name: &str,
        squash_records: RecordKind,
    ) -> Result<Self, Error> {
        crate::proposal_file::check_release_name(release_name)?;
        let tree = catalog.tree();
        if let Some(existing) =
            tree.releases().iter().find(|release| release.name.as_str().eq_ignore_ascii_case(release_name))
        {
            return Err(Error::refused(format!("release {} already exists", existing.name)));
        }
        let development = tree.release(tree.development());
        if development.migrations.is_empty() {
            return Err(Error::refused("there are no development migrations to release"));
        }
        crate::source_check::ensure_source_matches(catalog, layout, development.migrations.clone())?;
        let checksums = development
            .migrations
            .iter()
            .map(|id| ChecksumEntry { migration: id.to_string(), checksum: catalog.migration(*id).checksum.to_hex() })
            .collect();
        let settings_path = layout.settings_path();
        let settings_text = fs::read_to_string(&settings_path).at(&settings_path)?;
        let settings = Settings::parse(&settings_text)
            .map_err(|error| Error::refused(format!("{}: {}", settings_path.display(), error.problems.join("; "))))?;
        let settings_error =
            |problems: &[String]| Error::refused(format!("{}: {}", settings_path.display(), problems.join("; ")));
        let new_release = NewRelease::cut(&settings, release_name, checksums);
        let text = new_release.add_to(&settings_text).map_err(|error| settings_error(&error.problems.into_vec()))?;
        let released: Vec<String> = development.migrations.iter().map(ToString::to_string).collect();
        let new_settings_text = convert_squash_records(&text, &settings, &released, squash_records)
            .map_err(|error| settings_error(&error.problems.into_vec()))?;
        let cut = ReleaseCut {
            layout: layout.clone(),
            release_name: release_name.to_owned(),
            parent: new_release.release.parent,
            migrations: development.migrations.iter().map(ToString::to_string).collect(),
            new_settings_text,
            schema_settings: settings.schema.clone(),
        };
        for (from, to) in cut.moves() {
            if to.exists() {
                return Err(Error::refused(format!("{} already exists; nothing was changed", to.display())));
            }
            if !from.is_dir() {
                return Err(Error::refused(format!("{} is missing; nothing was changed", from.display())));
            }
        }
        Ok(cut)
    }

    /// The release the cut builds on; `None` for the first release.
    pub fn parent(&self) -> Option<&str> {
        self.parent.as_deref()
    }

    /// The migrations it releases, in run order.
    pub fn migrations(&self) -> &[String] {
        &self.migrations
    }

    fn moves(&self) -> Vec<(PathBuf, PathBuf)> {
        let release_folder = self.layout.release_path(&self.release_name);
        self.migrations.iter().map(|id| (self.layout.development_path().join(id), release_folder.join(id))).collect()
    }

    /// Move the migrations into the release's folder, write its expected
    /// schema (`built`: the schema the verification built for the
    /// development migrations, [`VerificationReport::built_schema`](crate::verify::VerificationReport::built_schema))
    /// and the settings file, all or nothing: on a failure halfway everything
    /// is undone.
    pub fn apply(self, built: &DatabaseSchema) -> Result<CutRelease, Error> {
        let settings_path = self.layout.settings_path();
        let temporary = settings_path.with_extension("toml.new");
        let release_folder = self.layout.release_path(&self.release_name);
        let moves = self.moves();
        let schema_files = expected_schema_files(&self.layout, &self.release_name, &self.schema_settings, built)?;
        FileChanges::apply_all_or_nothing(
            &format!("cutting release {}", self.release_name),
            |changes| {
                for (from, to) in &moves {
                    changes.rename(from, to)?;
                }
                for (path, text) in &schema_files {
                    changes.create_file(path, text)?;
                }
                changes.replace_file(&settings_path, &self.new_settings_text, &temporary)
            },
            || {
                let _ = fs::remove_file(&temporary);
                let _ = fs::remove_dir(&release_folder);
            },
        )?;
        let schema_files = schema_files.iter().map(|(path, _)| self.layout.relative(path)).collect();
        Ok(CutRelease {
            release_name: self.release_name,
            parent: self.parent,
            migrations: self.migrations,
            schema_files,
        })
    }
}

/// `text` with the squash records of the `released` migrations, and the
/// records that outlived their migration during the development now
/// released ([`SquashRecord::in_development`]), converted as `kind` says
/// (see [`ReleaseCut::plan`]). Records of earlier releases stay as they are,
/// unless they lead nowhere ([`SettingsEditor::finish`] drops those).
fn convert_squash_records(
    text: &str,
    settings: &Settings,
    released: &[String],
    kind: RecordKind,
) -> Result<String, sqlx_schema_layout::SettingsError> {
    let records: Vec<&SquashRecord> = settings
        .squashed
        .iter()
        .filter(|record| released.contains(&record.migration) || record.in_development)
        .collect();
    let mut editor = SettingsEditor::new(text)?;
    match kind {
        RecordKind::HashAndIds => records.iter().for_each(|record| editor.release_squash_record(&record.migration)),
        RecordKind::None => records.iter().for_each(|record| editor.remove_squash_record(&record.migration)),
        RecordKind::Hash => {
            // Each named record becomes the fingerprint of its squash (all
            // that squash merged away), as a squash recorded as `hash`
            // writes it: the merged migrations of one squash stay
            // recognisable together, those of different squashes apart. One
            // that outlived its migration is keyed by that migration's token
            // instead of its id.
            for record in &records {
                let ReplacedMigrations::Migrations(entries) = &record.replaced else {
                    editor.release_squash_record(&record.migration);
                    continue;
                };
                let hash = record.squash.clone().unwrap_or_else(|| {
                    crate::migration::fingerprint(
                        entries.iter().map(|entry| (entry.migration.as_str(), entry.checksum.as_str())),
                    )
                });
                let migration = match &record.checksum {
                    Some(checksum) => {
                        editor.remove_squash_record(&record.migration);
                        crate::migration::migration_token(&record.migration, checksum)
                    }
                    None => record.migration.clone(),
                };
                editor.add_squash_record(&SquashRecord {
                    migration,
                    replaced: ReplacedMigrations::Hash(hash),
                    squash: None,
                    checksum: None,
                    squashed_into: record.squashed_into.clone(),
                    in_development: false,
                });
            }
        }
    }
    editor.finish()
}

impl std::fmt::Display for CutRelease {
    /// The release, its parent and its migrations.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let parent =
            self.parent.as_deref().map_or_else(|| "the first release".to_owned(), |parent| format!("on {parent}"));
        write!(formatter, "release {} cut ({parent}) with {}", self.release_name, self.migrations.join(", "))?;
        if !self.schema_files.is_empty() {
            write!(formatter, "; expected schema: {}", self.schema_files.join(", "))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::catalog::{CatalogDefinition, EmbeddedMigrations};
    use crate::migration::{DirectionFiles, EmbeddedMigration, SqlFile};
    use crate::plan::{AppliedMigrationSet, UpgradePlan};
    use crate::release::ReleaseDefinition;

    const UP: &[SqlFile] = &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE a (x int);\n" }];

    /// A project with development migrations and no release yet.
    fn catalog() -> MigrationCatalog {
        static MIGRATIONS: &[EmbeddedMigration] = &[EmbeddedMigration {
            id: "0001_a",
            up: DirectionFiles { pre: UP, post: &[], abort: None },
            down: DirectionFiles::EMPTY,
            depends_on: &[],
            copy_of: None,
        }];
        static RELEASES: &[ReleaseDefinition] = &[ReleaseDefinition::first_development(&["0001_a"])];
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: &[],
                released_checksums: Some(&[]),
                squashed: &[],
            },
            migration_definitions: &[],
        })
        .unwrap()
    }

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn before_the_first_release_development_builds_on_an_empty_database() {
        let catalog = catalog();
        let tree = catalog.tree();
        assert!(!tree.has_releases());
        assert_eq!(tree.main_head(), tree.development());
        let plan = UpgradePlan::compute(&catalog, &AppliedMigrationSet::default(), tree.development()).unwrap();
        assert_eq!(plan.migrations_to_apply.len(), 1);
    }

    #[test]
    fn the_first_cut_makes_the_root_release() {
        let root = std::env::temp_dir().join(format!("sqlx_schema_first_cut_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        write(&root, "sqlx-schema.toml", "# A new project.\nnaming = \"sequence\"\n");
        write(&root, "migrations/dev/0001_a/up.pre.sql", "CREATE TABLE a (x int);\n");
        let (layout, _) = MigrationsLayout::locate(&root).unwrap();
        let catalog = catalog();

        assert!(ReleaseCut::plan(&catalog, &layout, "development", RecordKind::Hash).is_err(), "a reserved name");
        let cut = ReleaseCut::plan(&catalog, &layout, "1.0.0", RecordKind::Hash).unwrap();
        assert_eq!(cut.parent(), None);
        let cut = cut.apply(&DatabaseSchema::default()).unwrap();
        assert_eq!(
            cut.to_string(),
            "release 1.0.0 cut (the first release) with 0001_a; expected schema: migrations/rel/1.0.0/schema.json"
        );

        let (layout, settings) = MigrationsLayout::locate(&root).unwrap();
        let tree = layout.scan(&settings).unwrap();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(settings.releases[0].name, "1.0.0");
        assert_eq!(settings.releases[0].parent, None);
        assert_eq!(settings.releases[0].checksums[0].checksum, catalog.migrations()[0].checksum.to_hex());
        assert_eq!(settings.development_parent.as_deref(), Some("1.0.0"));
        assert_eq!(tree.releases[0].migrations[0].migration_id, "0001_a");
        assert_eq!(tree.releases[0].expected_schema.as_ref().map(|files| files.schema.1), Some(SchemaFileFormat::Json));
        assert!(tree.development.is_empty());
    }

    #[test]
    fn a_cut_turns_named_squash_records_into_one_fingerprint_or_drops_them() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let text = format!(
            "[development]\nparent = \"R1\"\n[releases.R1]\n[releases.R2]\nparent = \"R1\"\n\
             [squashed]\n0010_squashed = {{ replaced = {{ 0008_x = \"{a}\", 0009_y = \"{b}\" }} }}\n"
        );
        let settings = Settings::parse(&text).unwrap();
        let released = vec!["0010_squashed".to_owned()];

        let hashed =
            Settings::parse(&convert_squash_records(&text, &settings, &released, RecordKind::Hash).unwrap()).unwrap();
        let expected = crate::migration::fingerprint([("0008_x", a.as_str()), ("0009_y", b.as_str())]);
        assert_eq!(hashed.squash_record("0010_squashed").unwrap().replaced, ReplacedMigrations::Hash(expected));

        let kept = convert_squash_records(&text, &settings, &released, RecordKind::HashAndIds).unwrap();
        assert_eq!(Settings::parse(&kept).unwrap().squashed, settings.squashed);
        let dropped = convert_squash_records(&text, &settings, &released, RecordKind::None).unwrap();
        assert!(Settings::parse(&dropped).unwrap().squashed.is_empty());
        let unreleased = convert_squash_records(&text, &settings, &[], RecordKind::None).unwrap();
        assert_eq!(Settings::parse(&unreleased).unwrap().squashed, settings.squashed, "only the released ones change");
    }

    #[test]
    fn records_of_different_squashes_keep_different_fingerprints() {
        let digits = |digit: char| std::iter::repeat_n(digit, 64).collect::<String>();
        let (one, two) = (digits('1'), digits('2'));
        // Two merged migrations of one squash (group `one`) and one of another.
        let text = format!(
            "[releases.R1]\n[development]\nparent = \"R1\"\n[squashed]\n\
             0010_squashed = {{ replaced = {{ 0008_a = \"{a}\" }}, squash = \"{one}\" }}\n\
             0012_squashed = {{ replaced = {{ 0011_b = \"{b}\" }}, squash = \"{one}\" }}\n\
             0020_squashed = {{ replaced = {{ 0019_c = \"{c}\" }}, squash = \"{two}\" }}\n",
            a = digits('a'),
            b = digits('b'),
            c = digits('c'),
        );
        let settings = Settings::parse(&text).unwrap();
        let released: Vec<String> = ["0010_squashed", "0012_squashed", "0020_squashed"].map(str::to_owned).to_vec();
        let hashed =
            Settings::parse(&convert_squash_records(&text, &settings, &released, RecordKind::Hash).unwrap()).unwrap();
        let hash_of = |id: &str| hashed.squash_record(id).unwrap().replaced.clone();
        assert_eq!(hash_of("0010_squashed"), ReplacedMigrations::Hash(one.clone()));
        assert_eq!(hash_of("0012_squashed"), ReplacedMigrations::Hash(one), "the same squash");
        assert_eq!(hash_of("0020_squashed"), ReplacedMigrations::Hash(two), "another squash");
    }

    #[test]
    fn a_record_that_outlived_its_migration_is_converted_too_and_keyed_by_its_token() {
        let digits = |digit: char| std::iter::repeat_n(digit, 64).collect::<String>();
        let (first, earlier, second) = (digits('1'), digits('e'), digits('2'));
        // 0010_squashed was squashed again into 0010_squashed_1a2b3c4d.
        let text = format!(
            "[releases.R1]\n[development]\nparent = \"R1\"\n[squashed]\n\
             0010_squashed = {{ replaced = {{ 0010_a = \"{a}\" }}, squash = \"{first}\", checksum = \"{earlier}\", squashed_into = \"{second}\", development = true }}\n\
             0010_squashed_1a2b3c4d = {{ replaced = {{ 0010_squashed = \"{earlier}\" }}, squash = \"{second}\" }}\n",
            a = digits('a'),
        );
        let settings = Settings::parse(&text).unwrap();
        let released = vec!["0010_squashed_1a2b3c4d".to_owned()];
        let hashed =
            Settings::parse(&convert_squash_records(&text, &settings, &released, RecordKind::Hash).unwrap()).unwrap();
        assert!(hashed.squash_record("0010_squashed").is_none(), "no name is left");
        let token = crate::migration::migration_token("0010_squashed", &earlier);
        assert_eq!(hashed.squash_record(&token).unwrap().replaced, ReplacedMigrations::Hash(first));
        // It still names the later squash, whose record is now its fingerprint.
        assert_eq!(hashed.squash_record(&token).unwrap().squashed_into.as_ref(), Some(&second));
        assert_eq!(
            hashed.squash_record("0010_squashed_1a2b3c4d").unwrap().replaced,
            ReplacedMigrations::Hash(second.clone())
        );
        let dropped = convert_squash_records(&text, &settings, &released, RecordKind::None).unwrap();
        assert!(Settings::parse(&dropped).unwrap().squashed.is_empty());
        let kept =
            Settings::parse(&convert_squash_records(&text, &settings, &released, RecordKind::HashAndIds).unwrap())
                .unwrap();
        assert!(!kept.squash_record("0010_squashed").unwrap().in_development, "released now");

        // An earlier release's kept record stays whatever this cut records.
        let earlier = text.replace(", development = true", "");
        let settings = Settings::parse(&earlier).unwrap();
        let next = vec!["0020_other".to_owned()];
        for kind in [RecordKind::None, RecordKind::Hash, RecordKind::HashAndIds] {
            let converted =
                Settings::parse(&convert_squash_records(&earlier, &settings, &next, kind).unwrap()).unwrap();
            assert_eq!(converted.squashed, settings.squashed, "{kind:?}");
        }
    }
}
