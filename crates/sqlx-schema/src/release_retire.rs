//! Retiring end-of-life releases: the history up to the oldest release still
//! supported folds into one baseline migration.
//!
//! `release retire --into R2` replaces the migrations of R2's whole lineage
//! with one SQL migration (`<prefix of the first>_baseline`), makes R2 the
//! root, removes the releases before it and the side lines named with
//! `--retire` (end of life too), and records what the baseline replaced, so
//! databases at R2 or later recognise it. A fresh database is empty, so the
//! baseline is the migrations' SQL without their Rust code (which converts
//! data there is none of), the SQL between the steps of a squash's merged
//! code (in its code file only) included; verification compares it with the full history
//! from an empty database, schema and data, and refuses a difference (such as
//! reference data written by code).

use std::fs;
use std::path::PathBuf;

use sqlx_schema_layout::code::{CodeDirectory, declared_module};
use sqlx_schema_layout::{
    ChecksumEntry, LoadedDirectionFiles, LoadedMigration, MigrationsLayout, RecordKind, ReplacedMigrations,
    SettingsEditor, SquashRecord,
};

use crate::catalog::MigrationCatalog;
use crate::error::{Error, FileContext};
use crate::file_changes::FileChanges;
use crate::migration::{Direction, Migration, MigrationId};
use crate::release::{ReleaseKind, ReleaseName};
use crate::schema::DatabaseSchema;
use crate::squash::{ExecutableSquash, SquashDraft};

/// What to retire.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetireRequest {
    /// The oldest release still supported; its lineage becomes the baseline.
    pub into: String,
    /// Releases on other lines (not leading to `into`) that are end of life
    /// too; every such release must be named.
    pub retire: Vec<String>,
    /// How the baseline records what it replaced: `Hash` or `HashAndIds`
    /// (databases at `into` or later must recognise it, so `None` is refused).
    pub record: RecordKind,
}

/// A retirement, planned and checked before anything changes.
#[derive(Debug)]
pub struct ReleaseRetirement {
    request: RetireRequest,
    layout: MigrationsLayout,
    into: ReleaseName,
    retired_releases: Vec<String>,
    retired_migrations: Vec<MigrationId>,
    /// (retired original, kept copy): the copy runs the original's code.
    inherited_code: Vec<(MigrationId, MigrationId)>,
    baseline: LoadedMigration,
    executable: ExecutableSquash,
    new_settings_text: String,
}

/// What [`ReleaseRetirement::apply`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RetiredReleases {
    /// The release that is now the root.
    pub into: String,
    /// The releases removed.
    pub retired_releases: Vec<String>,
    /// The baseline migration.
    pub baseline: String,
    /// How many migrations it replaced, and how many of other retired lines were removed.
    pub replaced: usize,
    /// Code files of retired migrations that were deleted, relative to the crate.
    pub deleted_code_files: Vec<String>,
    /// Code files of retired migrations that kept backport copies run, moved
    /// to the copy's name (from, to), relative to the crate.
    pub moved_code_files: Vec<(String, String)>,
}

impl ReleaseRetirement {
    /// Plan retiring everything before `request.into` (and the side lines in
    /// `request.retire`) in the migration set of `layout`, which must match
    /// `catalog` (the build).
    pub fn plan(catalog: &MigrationCatalog, layout: &MigrationsLayout, request: &RetireRequest) -> Result<Self, Error> {
        let tree = catalog.tree();
        if request.record == RecordKind::None {
            return Err(Error::refused(
                "databases at the release must recognise the baseline; record it as hash or hash+ids",
            ));
        }
        let into = tree
            .find(&request.into)
            .filter(|release| release.kind == ReleaseKind::Released)
            .ok_or_else(|| Error::refused(format!("`{}` is not a released release", request.into)))?
            .name;
        if tree.release(into).parent.is_none() {
            return Err(Error::refused(format!("{into} is the root already; there is nothing before it to retire")));
        }
        if !tree.is_ancestor(into, tree.main_head()) {
            return Err(Error::refused(format!(
                "{into} is not on the main line (it does not lead to {}); retire into a main-line release",
                tree.main_head()
            )));
        }
        let on_the_way: Vec<ReleaseName> =
            tree.path_from_root(into).into_iter().filter(|release| *release != into).collect();
        // Releases neither before `into` nor after it: other lines, end of life too.
        let side_lines: Vec<ReleaseName> = tree
            .releases()
            .iter()
            .filter(|release| release.kind == ReleaseKind::Released)
            .map(|release| release.name)
            .filter(|release| !tree.is_ancestor(*release, into) && !tree.is_ancestor(into, *release))
            .collect();
        let unnamed: Vec<String> =
            side_lines.iter().map(ToString::to_string).filter(|release| !request.retire.contains(release)).collect();
        if !unnamed.is_empty() {
            return Err(Error::refused(format!(
                "releases {} do not lead to {into}, so they would be left without a way forward; \
                 name them with --retire if they are end of life too",
                unnamed.join(", ")
            )));
        }
        for named in &request.retire {
            if !side_lines.iter().any(|release| release.as_str() == named) {
                return Err(Error::refused(format!("`{named}` is not a release on another line than {into}")));
            }
        }

        let lineage = tree.lineage(into);
        let side_migrations: Vec<MigrationId> =
            side_lines.iter().flat_map(|release| tree.release(*release).migrations.clone()).collect();
        let retired_migrations: Vec<MigrationId> = lineage.iter().chain(&side_migrations).copied().collect();
        crate::source_check::ensure_source_matches(catalog, layout, retired_migrations.clone())?;
        let inherited_code = inherited_code(catalog, layout, &retired_migrations)?;

        let migrations: Vec<&Migration> = lineage.iter().map(|id| catalog.migration(*id)).collect();
        let first = lineage.first().ok_or_else(|| Error::refused(format!("{into} has no migrations")))?;
        let prefix = first.as_str().split_once('_').map_or(first.as_str(), |(prefix, _)| prefix);
        let baseline_id = format!("{prefix}_baseline");
        layout.naming.order_key(&baseline_id).map_err(Error::refused)?;
        let down = if migrations.iter().all(|migration| migration.is_reversible()) {
            let reversed: Vec<&Migration> = migrations.iter().rev().copied().collect();
            baseline_files(&reversed, Direction::Down)?
        } else {
            LoadedDirectionFiles::default()
        };
        let baseline = LoadedMigration {
            migration_id: baseline_id.clone(),
            up: baseline_files(&migrations, Direction::Up)?,
            down,
            depends_on: Vec::new(),
            copy_of: None,
        };
        let baseline_migration = crate::leak::loaded_migration(&baseline, into);
        let executable = ExecutableSquash {
            base_release: None,
            replaced_migrations: lineage.clone(),
            migrations: vec![baseline_migration],
        };

        // The settings: the retired releases and migrations go, `into` becomes
        // the root with the baseline and its record.
        let settings_path = layout.settings_path();
        let settings_text = fs::read_to_string(&settings_path).at(&settings_path)?;
        let settings_error =
            |problems: Vec<String>| Error::refused(format!("{}: {}", settings_path.display(), problems.join("; ")));
        let mut editor =
            SettingsEditor::new(&settings_text).map_err(|error| settings_error(error.problems.into_vec()))?;
        for migration in &retired_migrations {
            editor.remove_migration(migration.as_str());
        }
        let retired_releases: Vec<String> = on_the_way.iter().chain(&side_lines).map(ToString::to_string).collect();
        for release in &retired_releases {
            editor.remove_release(release);
        }
        editor.make_root(into.as_str());
        editor.add_checksums(
            into.as_str(),
            &[ChecksumEntry { migration: baseline_id.clone(), checksum: baseline_migration.checksum.to_hex() }],
        );
        let replaced_entries: Vec<ChecksumEntry> = migrations
            .iter()
            .map(|migration| ChecksumEntry {
                migration: migration.id.to_string(),
                checksum: migration.checksum.to_hex(),
            })
            .collect();
        let replaced = match request.record {
            RecordKind::HashAndIds => ReplacedMigrations::Migrations(replaced_entries),
            _ => ReplacedMigrations::Hash(crate::migration::fingerprint(
                replaced_entries.iter().map(|entry| (entry.migration.as_str(), entry.checksum.as_str())),
            )),
        };
        editor.add_squash_record(&SquashRecord {
            migration: baseline_id,
            replaced,
            squash: None,
            checksum: None,
            squashed_into: None,
            in_development: false,
        });
        // A database that came to a kept release by way of a retired side
        // line ran the side line's fix in place of the kept forward-port it
        // satisfies (R1p3's fix instead of R2p1's): the forward-port stands
        // for it, recorded by name (released migrations, so nothing new is
        // revealed), and is recognised before the baseline.
        for side in &side_migrations {
            let satisfied: Vec<MigrationId> = catalog
                .migrations_made_unnecessary_by(*side)
                .iter()
                .copied()
                .filter(|kept| !retired_migrations.contains(kept))
                .collect();
            for kept in satisfied {
                let others = side_migrations
                    .iter()
                    .filter(|other| *other != side && catalog.migrations_made_unnecessary_by(**other).contains(&kept));
                if let Some(other) = others.into_iter().next() {
                    return Err(Error::refused(format!(
                        "{kept} is satisfied by both {side} and {other} on retired lines; retire one line at a time"
                    )));
                }
                let side_migration = catalog.migration(*side);
                editor.add_squash_record(&SquashRecord {
                    migration: kept.to_string(),
                    replaced: ReplacedMigrations::Migrations(vec![ChecksumEntry {
                        migration: side.to_string(),
                        checksum: side_migration.checksum.to_hex(),
                    }]),
                    squash: None,
                    checksum: None,
                    squashed_into: None,
                    in_development: false,
                });
            }
        }
        let new_settings_text = editor.finish().map_err(|error| settings_error(error.problems.into_vec()))?;

        Ok(ReleaseRetirement {
            request: request.clone(),
            layout: layout.clone(),
            into,
            retired_releases,
            retired_migrations,
            inherited_code,
            baseline,
            executable,
            new_settings_text,
        })
    }

    /// The baseline against the history it replaces, for
    /// [`Verifier::verify_squash`](crate::verify::Verifier::verify_squash)
    /// (from an empty database).
    pub fn executable(&self) -> &ExecutableSquash {
        &self.executable
    }

    /// The baseline's SQL files, for review.
    pub fn baseline(&self) -> &LoadedMigration {
        &self.baseline
    }

    /// Replace the files, all or nothing: the retired releases' folders and
    /// the migrations of `into` move out, the baseline moves in, the code
    /// files of retired migrations and their declarations go, and the
    /// settings file is replaced. First the retirement is planned again from
    /// the files as they are now: it refuses when anything changed since it
    /// was planned (an edit during the verification would otherwise go
    /// unverified, or be deleted with the retired files). `into` keeps its
    /// expected schema file; one cut before sqlx-schema 0.3 has none and
    /// gets `built` (the schema of the history the baseline replaces,
    /// [`VerificationReport::built_schema`](crate::verify::VerificationReport::built_schema)`("squash")`).
    pub fn apply(self, catalog: &MigrationCatalog, built: Option<&DatabaseSchema>) -> Result<RetiredReleases, Error> {
        let now = ReleaseRetirement::plan(catalog, &self.layout, &self.request)?;
        if now.new_settings_text != self.new_settings_text
            || now.baseline != self.baseline
            || now.retired_releases != self.retired_releases
            || now.inherited_code != self.inherited_code
        {
            return Err(Error::refused("the migration set changed while the retirement was verified; run it again"));
        }
        let holding = self.layout.proposals_path().join(".retire");
        if holding.exists() {
            // Left by a retirement that failed and could not undo everything:
            // it may hold the only copy of files to move back by hand.
            return Err(Error::refused(format!(
                "{} is left from an earlier retirement that could not be undone; move its files back (or delete \
                 it if nothing there is needed) and run the retirement again",
                self.layout.relative(&holding)
            )));
        }
        let into_folder = self.layout.release_path(self.into.as_str());
        let mut moves: Vec<(PathBuf, PathBuf)> = Vec::new();
        for release in &self.retired_releases {
            let folder = self.layout.release_path(release);
            if folder.exists() {
                moves.push((folder, holding.join("releases").join(release)));
            }
        }
        if let Ok(entries) = fs::read_dir(&into_folder) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    moves.push((entry.path(), holding.join("into").join(entry.file_name())));
                }
            }
        }
        let code = CodeDirectory::in_crate(&self.layout.crate_directory);
        let mut deleted_code_files = Vec::new();
        let mut moved_code_files = Vec::new();
        for migration in &self.retired_migrations {
            let Some(path) = code.code_of(migration.as_str()) else { continue };
            match self.inherited_code.iter().find(|(original, _)| original == migration) {
                Some((_, copy)) => {
                    let target = if path.is_dir() {
                        code.directory.join(format!("m{copy}"))
                    } else {
                        code.directory.join(format!("m{copy}.rs"))
                    };
                    moved_code_files.push((self.layout.relative(&path), self.layout.relative(&target)));
                    moves.push((path, target));
                }
                None => {
                    deleted_code_files.push(self.layout.relative(&path));
                    moves.push((path.clone(), holding.join("code").join(path.file_name().unwrap_or_default())));
                }
            }
        }
        // The module file declares the code modules (`catalog!` refuses an
        // undeclared one), so it exists when code files go; it must lose
        // their declarations, or the crate no longer compiles.
        let module_file = code.module_file();
        let module_text = if deleted_code_files.is_empty() && moved_code_files.is_empty() {
            None
        } else {
            let text = fs::read_to_string(&module_file).at(&module_file)?;
            let mut text: String = text
                .lines()
                .filter(|line| {
                    declared_module(line).is_none_or(|module| {
                        !self.retired_migrations.iter().any(|migration| module == format!("m{migration}"))
                    })
                })
                .map(|line| format!("{line}\n"))
                .collect();
            for (_, copy) in &self.inherited_code {
                text.push_str(&format!("pub mod m{copy};\n"));
            }
            Some(text)
        };
        // Staged last, after everything that can fail by reading: the holding
        // folder exists only while files move, so a leftover one means an
        // undo that did not finish.
        let baseline_staged = holding.join("baseline").join(&self.baseline.migration_id);
        let sql = [&self.baseline.up, &self.baseline.down]
            .into_iter()
            .flat_map(|direction| direction.pre.iter())
            .map(|file| (file.file_name.as_str(), file.sql.as_str()));
        if let Err(error) = crate::proposal_file::write_files(&baseline_staged, sql) {
            let _ = fs::remove_dir_all(&holding);
            return Err(error);
        }
        let settings_path = self.layout.settings_path();
        let baseline_target = into_folder.join(&self.baseline.migration_id);
        let schema_files = match built {
            Some(built) if catalog.tree().release(self.into).expected_schema.is_none() => {
                let settings = sqlx_schema_layout::Settings::parse(&self.new_settings_text)
                    .map_err(|error| Error::refused(error.problems.join("; ")))?;
                crate::release_cut::expected_schema_files(&self.layout, self.into.as_str(), &settings.schema, built)?
            }
            _ => Vec::new(),
        };
        let result = FileChanges::apply_all_or_nothing(
            &format!("retiring the releases before {}", self.into),
            |changes| {
                for (from, to) in &moves {
                    changes.rename(from, to)?;
                }
                changes.rename(&baseline_staged, &baseline_target)?;
                for (path, text) in &schema_files {
                    changes.create_file(path, text)?;
                }
                if let Some(text) = &module_text {
                    changes.replace_file(&module_file, text, &holding.join("mod.rs.new"))?;
                }
                changes.replace_file(&settings_path, &self.new_settings_text, &holding.join("settings.new"))
            },
            || {},
        );
        if holding_can_go(&result) {
            let _ = fs::remove_dir_all(&holding);
        }
        result?;
        Ok(RetiredReleases {
            into: self.into.to_string(),
            retired_releases: self.retired_releases,
            baseline: self.baseline.migration_id,
            replaced: self.retired_migrations.len(),
            deleted_code_files,
            moved_code_files,
        })
    }
}

/// The kept backport copies that run the code of a retired migration (they
/// have no code file of their own, and the nearest code file along
/// `[copies]` is a retired one's): (that retired migration, the copy).
/// Retiring forgets the original in `[copies]`, so its code file moves to
/// the copy's name: the copy runs the same code, with the same checksum.
fn inherited_code(
    catalog: &MigrationCatalog,
    layout: &MigrationsLayout,
    retired: &[MigrationId],
) -> Result<Vec<(MigrationId, MigrationId)>, Error> {
    let code = CodeDirectory::in_crate(&layout.crate_directory);
    let mut pairs: Vec<(MigrationId, MigrationId)> = Vec::new();
    for migration in catalog.migrations() {
        if retired.contains(&migration.id) || code.code_of(migration.id.as_str()).is_some() {
            continue;
        }
        let mut current = migration;
        let mut with_code = None;
        // Bounded, so a cycle of copies ends.
        for _ in 0..catalog.migrations().len() {
            let Some(original) = current.files.copy_of.and_then(|original| catalog.find_migration(original)) else {
                break;
            };
            if !retired.contains(&original.id) {
                break; // A kept original keeps its code file; the copy follows it.
            }
            if code.code_of(original.id.as_str()).is_some() {
                with_code = Some(original.id);
                break;
            }
            current = original;
        }
        let Some(original) = with_code else { continue };
        if let Some((_, other)) = pairs.iter().find(|(known, _)| *known == original) {
            return Err(Error::refused(format!(
                "{other} and {} both run the code of {original}, which is retired; give one of them a code \
                 file of its own (a copy of src/migrations/m{original}.rs, declared in the module file) first",
                migration.id
            )));
        }
        pairs.push((original, migration.id));
    }
    Ok(pairs)
}

/// The baseline's files in `direction`: the SQL of `migrations` (in the
/// order they run in it) without their code, as numbered pre files that
/// commit where the originals commit, as a squash makes them, so a
/// statement that runs outside a transaction stays alone in its file and a
/// label added to an enum commits before what may use it. The SQL between
/// the steps of a squash's merged code is in its code file only; it comes
/// in the code's place, a file per step.
fn baseline_files(migrations: &[&Migration], direction: Direction) -> Result<LoadedDirectionFiles, Error> {
    let prefix = match direction {
        Direction::Up => "up",
        Direction::Down => "down",
    };
    Ok(LoadedDirectionFiles {
        pre: crate::squash::numbered_files(prefix, "pre", &SquashDraft::sql_files(migrations, direction)?),
        ..LoadedDirectionFiles::default()
    })
}

/// Whether the holding folder may be deleted after `result`: unless the
/// changes failed and could not all be undone, in which case the error tells
/// the user to move files back from it by hand.
fn holding_can_go(result: &Result<(), Error>) -> bool {
    !matches!(result, Err(Error::ChangesFailed { not_undone, .. }) if !not_undone.is_empty())
}

impl std::fmt::Display for RetiredReleases {
    /// The new root, what went, and what to do next.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} is the root now, with {} in place of {} migrations\nretired: {}",
            self.into,
            self.baseline,
            self.replaced,
            self.retired_releases.join(", ")
        )?;
        if !self.deleted_code_files.is_empty() {
            write!(formatter, "\ndeleted: {}", self.deleted_code_files.join(", "))?;
        }
        for (from, to) in &self.moved_code_files {
            write!(formatter, "\nmoved: {from} -> {to} (the backport copy runs it)")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_that_could_not_be_moved_back_are_kept() {
        let failed = |not_undone: sqlx_schema_layout::Problems| {
            Err(Error::ChangesFailed {
                description: "retiring".to_owned(),
                source: Box::new(Error::refused("disk full")),
                not_undone,
            })
        };
        assert!(holding_can_go(&Ok(())));
        assert!(holding_can_go(&failed(sqlx_schema_layout::Problems::new())), "everything was undone");
        assert!(!holding_can_go(&failed(sqlx_schema_layout::Problems::one("move x back to y: denied"))));
    }

    #[test]
    fn the_baseline_keeps_statements_outside_a_transaction_alone_and_labels_committed() {
        use crate::catalog::{CatalogDefinition, EmbeddedMigrations};
        use crate::migration::{DirectionFiles, EmbeddedMigration, SqlFile};
        use crate::release::ReleaseDefinition;
        const fn migration(id: &'static str, up: &'static [SqlFile], down: &'static [SqlFile]) -> EmbeddedMigration {
            EmbeddedMigration {
                id,
                up: DirectionFiles { pre: up, post: &[], abort: None },
                down: DirectionFiles { pre: down, post: &[], abort: None },
                depends_on: &[],
                copy_of: None,
            }
        }
        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration(
                "0001_table",
                &[SqlFile {
                    file_name: "up.pre.sql",
                    sql: "CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE t (x int);",
                }],
                &[SqlFile { file_name: "down.pre.sql", sql: "DROP TABLE t; DROP TYPE mood;" }],
            ),
            migration(
                "0002_index",
                &[SqlFile { file_name: "up.pre.sql", sql: "CREATE INDEX CONCURRENTLY t_x ON t (x);" }],
                &[SqlFile { file_name: "down.pre.sql", sql: "DROP INDEX CONCURRENTLY t_x;" }],
            ),
            migration(
                "0003_label",
                &[SqlFile { file_name: "up.pre.sql", sql: "ALTER TYPE mood ADD VALUE 'ok';" }],
                &[SqlFile { file_name: "down.pre.sql", sql: "SELECT 1;" }],
            ),
            migration(
                "0004_use",
                &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE u (m mood DEFAULT 'ok');" }],
                &[SqlFile { file_name: "down.pre.sql", sql: "DROP TABLE u;" }],
            ),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["0001_table", "0002_index", "0003_label", "0004_use"]),
            ReleaseDefinition::development("R1", &[]),
        ];
        let catalog = MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: &[],
                released_checksums: None,
                squashed: &[],
            },
            migration_definitions: &[],
        })
        .unwrap();
        let migrations: Vec<&Migration> =
            MIGRATIONS.iter().map(|migration| catalog.migration(MigrationId::new(migration.id))).collect();
        let up = baseline_files(&migrations, Direction::Up).unwrap();
        let names: Vec<&str> = up.pre.iter().map(|file| file.file_name.as_str()).collect();
        assert_eq!(names, ["up.pre.sql", "up.pre.2.sql", "up.pre.3.sql", "up.pre.4.sql"]);
        for file in &up.pre {
            assert!(crate::sql_text::outside_transaction(&file.sql).is_ok(), "{}", file.sql);
        }
        assert!(up.pre[1].sql.contains("CONCURRENTLY") && !up.pre[1].sql.contains("CREATE TABLE"), "{up:?}");
        assert!(up.pre[2].sql.contains("ADD VALUE") && !up.pre[2].sql.contains("DEFAULT 'ok'"), "{up:?}");
        let reversed: Vec<&Migration> = migrations.iter().rev().copied().collect();
        let down = baseline_files(&reversed, Direction::Down).unwrap();
        for file in &down.pre {
            assert!(crate::sql_text::outside_transaction(&file.sql).is_ok(), "{}", file.sql);
        }
        assert_eq!(down.pre.len(), 3, "{down:?}");
    }

    #[test]
    fn the_baseline_keeps_the_sql_between_the_steps_of_merged_code() {
        use crate::catalog::{CatalogDefinition, EmbeddedMigrations};
        use crate::migration::{DirectionFiles, EmbeddedMigration, MigrationDefinition, SqlFile};
        use crate::release::ReleaseDefinition;
        use crate::steps::{Step, Steps};
        // A squash's result, released: code, SQL, code (itself merged), in
        // its code file only, between the pre and post files.
        static NESTED: &[Step] = &[Step::Code(None), Step::Sql("CREATE TABLE nested (x int);")];
        static UP: &[Step] = &[
            Step::Code(None),
            Step::Sql("CREATE TABLE between (x int);"),
            Step::Code(Some(|| Box::new(Steps::new(NESTED, &[])))),
        ];
        static DOWN: &[Step] = &[Step::Code(None), Step::Sql("DROP TABLE between;"), Step::Code(None)];
        static MIGRATIONS: &[EmbeddedMigration] = &[EmbeddedMigration {
            id: "0001_squashed",
            up: DirectionFiles {
                pre: &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE before (x int);" }],
                post: &[SqlFile { file_name: "up.post.sql", sql: "CREATE TABLE after (x int);" }],
                abort: None,
            },
            down: DirectionFiles {
                pre: &[SqlFile { file_name: "down.pre.sql", sql: "DROP TABLE after, nested;" }],
                post: &[SqlFile { file_name: "down.post.sql", sql: "DROP TABLE before;" }],
                abort: None,
            },
            depends_on: &[],
            copy_of: None,
        }];
        static RELEASES: &[ReleaseDefinition] =
            &[ReleaseDefinition::released("R1", None, &["0001_squashed"]), ReleaseDefinition::development("R1", &[])];
        static DEFINITIONS: &[MigrationDefinition] = &[MigrationDefinition {
            code: Some(|| Box::new(Steps::new(UP, DOWN))),
            ..MigrationDefinition::defaults("0001_squashed")
        }];
        let catalog = MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: &[],
                released_checksums: None,
                squashed: &[],
            },
            migration_definitions: DEFINITIONS,
        })
        .unwrap();
        let migrations = [catalog.migration(MigrationId::new("0001_squashed"))];
        // The tables the files name, in the order they name them.
        let tables = |files: &LoadedDirectionFiles| -> Vec<&str> {
            let sql: String = files.pre.iter().map(|file| file.sql.as_str()).collect();
            let mut found: Vec<(usize, &str)> = ["before", "between", "nested", "after"]
                .into_iter()
                .filter_map(|table| sql.find(&format!("TABLE {table}")).map(|at| (at, table)))
                .collect();
            found.sort();
            found.into_iter().map(|(_, table)| table).collect()
        };
        let up = baseline_files(&migrations, Direction::Up).unwrap();
        assert_eq!(tables(&up), ["before", "between", "nested", "after"], "{up:?}");
        let down = baseline_files(&migrations, Direction::Down).unwrap();
        assert!(down.pre.iter().any(|file| file.sql.contains("DROP TABLE between;")), "{down:?}");
        assert!(down.pre.last().is_some_and(|file| file.sql.contains("DROP TABLE before;")), "{down:?}");
    }
}
