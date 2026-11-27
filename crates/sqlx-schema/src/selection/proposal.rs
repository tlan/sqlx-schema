//! Selection proposals: a planned release written to
//! `<migrations>/proposals/<release>/` for review, then accepted or rejected.
//!
//! The proposal directory holds `selection.toml` (the plan: which migrations,
//! why each was pulled in, warnings, and an optional verification result)
//! and, for a backport, one directory per copy, which the reviewer may edit.
//! `accept` plans the release again from the stored request and refuses when
//! the result differs (the catalog changed since), then copies the backport
//! migrations into place and updates `releases.toml`.

use std::fs;
use std::path::{Path, PathBuf};

use sqlx_schema_layout::toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, value};
use sqlx_schema_layout::{
    DevelopmentEntry, MIGRATION_FILE, MigrationManifest, NewRelease, PROPOSALS_DIRECTORY, RELEASES_FILE, ReleaseEntry,
    ReleasesFile, SatisfiesEntry, scan_migration_directory_at,
};

use super::{SelectionKind, SelectionPlan, SelectionRequest};
use crate::catalog::{CatalogDefinition, EmbeddedMigrations, MigrationCatalog};
use crate::dependencies::DependencyGraph;
use crate::error::Error;
use crate::file_changes::FileChanges;
use crate::migration::{EmbeddedMigration, MigrationDefinition, MigrationId};
use crate::release::{ReleaseDefinition, Satisfies};
use crate::staging::StagedDirectory;
use crate::verify::VerificationReport;

/// Name of the plan file inside a selection proposal directory.
pub const SELECTION_FILE: &str = "selection.toml";

/// One migration of the proposed release, as recorded in `selection.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposedSelectionMigration {
    /// Its id in the new release.
    pub id: String,
    /// The migration it is (main line) or copies (backport).
    pub original: String,
    /// SHA-256 of the original's files when proposed, in hex.
    pub checksum: String,
    /// True when it was selected, false when pulled in.
    pub selected: bool,
    /// `<dependent>: <reason>` for each dependency that pulled it in.
    pub needed_by: Vec<String>,
}

/// The result of an optional verification on a database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionVerification {
    /// No check failed.
    pub passed: bool,
    /// `<check>: <message>` for every failed check.
    pub failures: Vec<String>,
}

/// The contents of `selection.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionFile {
    /// The request the plan came from; `accept` plans it again.
    pub request: SelectionRequest,
    /// Main-line patch or backport.
    pub kind: SelectionKind,
    /// The release's migrations in run order.
    pub migrations: Vec<ProposedSelectionMigration>,
    /// Main-line patch: the development migrations that stay, in order.
    pub remaining_development: Vec<String>,
    /// Things for the reviewer.
    pub warnings: Vec<String>,
    /// Set after a verification on a database.
    pub verification: Option<SelectionVerification>,
}

fn checksum_hex(catalog: &MigrationCatalog, id: MigrationId) -> String {
    catalog.migration(id).checksum.as_bytes().iter().map(|byte| format!("{byte:02x}")).collect()
}

impl SelectionFile {
    fn from_plan(plan: &SelectionPlan, request: &SelectionRequest, catalog: &MigrationCatalog) -> Self {
        SelectionFile {
            request: request.clone(),
            kind: plan.kind,
            migrations: plan
                .migrations
                .iter()
                .map(|planned| ProposedSelectionMigration {
                    id: planned.id.clone(),
                    original: planned.original.as_str().to_owned(),
                    checksum: checksum_hex(catalog, planned.original),
                    selected: planned.selected,
                    needed_by: planned
                        .needed_by
                        .iter()
                        .map(|edge| format!("{}: {}", edge.migration, edge.reason))
                        .collect(),
                })
                .collect(),
            remaining_development: plan.remaining_development.iter().map(|id| id.as_str().to_owned()).collect(),
            warnings: plan.warnings.clone(),
            verification: None,
        }
    }

    /// The file's text (regenerated on every write).
    pub fn to_toml(&self) -> String {
        let strings = |items: &[String]| value(items.iter().map(String::as_str).collect::<Array>());
        let mut document = DocumentMut::new();
        document["release"] = value(self.request.release_name.as_str());
        document["parent"] = value(self.request.parent.as_str());
        document["kind"] = value(match self.kind {
            SelectionKind::MainLine => "main-line",
            SelectionKind::Backport => "backport",
        });
        document["selected"] = strings(&self.request.migrations);
        if let Some(prefix) = &self.request.copy_prefix {
            document["copy_prefix"] = value(prefix.as_str());
        }
        if self.kind == SelectionKind::MainLine {
            document["remaining_development"] = strings(&self.remaining_development);
        }
        document["warnings"] = strings(&self.warnings);
        let mut migrations = ArrayOfTables::new();
        for migration in &self.migrations {
            let mut table = Table::new();
            table["id"] = value(migration.id.as_str());
            table["original"] = value(migration.original.as_str());
            table["checksum"] = value(migration.checksum.as_str());
            table["selected"] = value(migration.selected);
            table["needed_by"] = strings(&migration.needed_by);
            migrations.push(table);
        }
        document["migration"] = Item::ArrayOfTables(migrations);
        if let Some(verification) = &self.verification {
            let mut table = Table::new();
            table["passed"] = value(verification.passed);
            table["failures"] = strings(&verification.failures);
            document["verification"] = Item::Table(table);
        }
        format!(
            "# A proposed release, written by `release propose`. Review it, then run\n\
             # `release accept {0}` or `release reject {0}`.\n{document}",
            self.request.release_name
        )
    }

    /// Parse the file's text.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let invalid = |problem: String| Error::refused(format!("{SELECTION_FILE} is invalid: {problem}"));
        let document = text.parse::<DocumentMut>().map_err(|error| invalid(error.to_string()))?;
        let string = |item: Option<&Item>, key: &str| {
            item.and_then(Item::as_str).map(str::to_owned).ok_or_else(|| invalid(format!("`{key}` must be a string")))
        };
        let strings = |item: Option<&Item>, key: &str| -> Result<Vec<String>, Error> {
            let array = item.and_then(Item::as_array).ok_or_else(|| invalid(format!("`{key}` must be an array")))?;
            array
                .iter()
                .map(|element| {
                    element.as_str().map(str::to_owned).ok_or_else(|| invalid(format!("`{key}` holds strings")))
                })
                .collect()
        };
        let kind = match string(document.get("kind"), "kind")?.as_str() {
            "main-line" => SelectionKind::MainLine,
            "backport" => SelectionKind::Backport,
            other => return Err(invalid(format!("unknown kind `{other}`"))),
        };
        let request = SelectionRequest {
            release_name: string(document.get("release"), "release")?,
            parent: string(document.get("parent"), "parent")?,
            migrations: strings(document.get("selected"), "selected")?,
            copy_prefix: document.get("copy_prefix").map(|item| string(Some(item), "copy_prefix")).transpose()?,
        };
        let mut migrations = Vec::new();
        let tables = document
            .get("migration")
            .and_then(Item::as_array_of_tables)
            .ok_or_else(|| invalid("[[migration]] tables are missing".to_owned()))?;
        for table in tables.iter() {
            migrations.push(ProposedSelectionMigration {
                id: string(table.get("id"), "id")?,
                original: string(table.get("original"), "original")?,
                checksum: string(table.get("checksum"), "checksum")?,
                selected: table.get("selected").and_then(Item::as_bool).unwrap_or(false),
                needed_by: strings(table.get("needed_by"), "needed_by")?,
            });
        }
        let verification = match document.get("verification").and_then(Item::as_table) {
            None => None,
            Some(table) => Some(SelectionVerification {
                passed: table.get("passed").and_then(Item::as_bool).unwrap_or(false),
                failures: strings(table.get("failures"), "failures")?,
            }),
        };
        Ok(SelectionFile {
            request,
            kind,
            migrations,
            remaining_development: match kind {
                SelectionKind::MainLine => strings(document.get("remaining_development"), "remaining_development")?,
                SelectionKind::Backport => Vec::new(),
            },
            warnings: strings(document.get("warnings"), "warnings")?,
            verification,
        })
    }
}

/// A selection proposal on disk.
#[derive(Debug)]
pub struct SelectionProposal {
    migrations_directory: PathBuf,
    file: SelectionFile,
}

/// What `accept` changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcceptedSelection {
    /// The new release.
    pub release_name: String,
    /// Migration directories created (backport copies).
    pub copied_migrations: Vec<String>,
    /// The release's migrations.
    pub migrations: Vec<String>,
    /// Cleanup that failed after the release was added (e.g. the proposal
    /// directory could not be deleted); a warning, not an error.
    pub leftover: Option<String>,
}

impl SelectionProposal {
    /// Plan `request` and write it as a proposal. Backport copies are
    /// written as migration directories inside the proposal.
    pub fn create(
        catalog: &MigrationCatalog,
        graph: &DependencyGraph,
        migrations_directory: &Path,
        request: &SelectionRequest,
    ) -> Result<(SelectionProposal, SelectionPlan), Error> {
        let plan = SelectionPlan::plan(catalog, graph, request)?;
        // Copies are written from this build's SQL, and accept edits the
        // files on disk: both must be what this build embeds.
        crate::source_check::ensure_source_matches(
            catalog,
            migrations_directory,
            plan.migrations.iter().map(|planned| planned.original),
        )?;
        let directory = proposal_directory(migrations_directory, &request.release_name);
        if directory.exists() {
            return Err(Error::refused(format!(
                "{} already exists; accept or reject that proposal first",
                directory.display()
            )));
        }
        for planned in &plan.migrations {
            if plan.kind == SelectionKind::Backport && migrations_directory.join(&planned.id).exists() {
                return Err(Error::refused(format!("migration directory {} already exists", planned.id)));
            }
        }
        // Built under a temporary name: a failure halfway leaves nothing.
        let staged = StagedDirectory::new(&directory)?;
        if plan.kind == SelectionKind::Backport {
            for planned in &plan.migrations {
                plan.write_copy(catalog, planned.original, &staged.path().join(&planned.id))?;
            }
        }
        let file = SelectionFile::from_plan(&plan, request, catalog);
        fs::write(staged.path().join(SELECTION_FILE), file.to_toml())?;
        staged.finish()?;
        Ok((SelectionProposal { migrations_directory: migrations_directory.to_owned(), file }, plan))
    }

    /// Read the proposal for `release_name`.
    pub fn read(migrations_directory: &Path, release_name: &str) -> Result<SelectionProposal, Error> {
        crate::squash::check_release_name(release_name)?;
        let path = proposal_directory(migrations_directory, release_name).join(SELECTION_FILE);
        let text = fs::read_to_string(&path).map_err(|error| {
            Error::refused(format!("no release proposal for {release_name}: cannot read {}: {error}", path.display()))
        })?;
        let file = SelectionFile::parse(&text)?;
        // On a case-insensitive filesystem `r3p1` finds R3p1's directory.
        if file.request.release_name != release_name {
            return Err(Error::refused(format!(
                "{} is for release {}, not {release_name}",
                path.display(),
                file.request.release_name
            )));
        }
        Ok(SelectionProposal { migrations_directory: migrations_directory.to_owned(), file })
    }

    /// Delete the proposal for `release_name` (only a directory that holds a
    /// `selection.toml`).
    pub fn reject(migrations_directory: &Path, release_name: &str) -> Result<(), Error> {
        let proposal = Self::read(migrations_directory, release_name)?;
        fs::remove_dir_all(proposal.directory())?;
        let _ = fs::remove_dir(migrations_directory.join(PROPOSALS_DIRECTORY));
        Ok(())
    }

    /// The plan as recorded.
    pub fn file(&self) -> &SelectionFile {
        &self.file
    }

    /// `<migrations>/proposals/<release>`.
    pub fn directory(&self) -> PathBuf {
        proposal_directory(&self.migrations_directory, &self.file.request.release_name)
    }

    fn write_file(&self) -> Result<(), Error> {
        Ok(fs::write(self.directory().join(SELECTION_FILE), self.file.to_toml())?)
    }

    /// Plan the stored request again and refuse when the result differs from
    /// the proposal, or an original's files changed: the proposal is stale.
    pub fn check_current(&self, catalog: &MigrationCatalog, graph: &DependencyGraph) -> Result<SelectionPlan, Error> {
        let stale = |why: String| {
            Error::refused(format!(
                "the proposal for {} is out of date ({why}); reject it and propose again",
                self.file.request.release_name
            ))
        };
        let plan = SelectionPlan::plan(catalog, graph, &self.file.request).map_err(|error| stale(error.to_string()))?;
        let current = SelectionFile::from_plan(&plan, &self.file.request, catalog);
        let pairs = |file: &SelectionFile| -> Vec<(String, String)> {
            file.migrations.iter().map(|migration| (migration.id.clone(), migration.original.clone())).collect()
        };
        if pairs(&current) != pairs(&self.file) || current.remaining_development != self.file.remaining_development {
            return Err(stale(format!(
                "a fresh plan differs from {SELECTION_FILE}: the migrations or their dependencies changed, or the \
                 file was edited by hand"
            )));
        }
        for (proposed, now) in self.file.migrations.iter().zip(&current.migrations) {
            if proposed.checksum != now.checksum {
                return Err(stale(format!("{} changed", proposed.original)));
            }
        }
        Ok(plan)
    }

    /// The release text and the backport copies, as accepting would write them.
    fn outcome(&self, catalog: &MigrationCatalog, graph: &DependencyGraph) -> Result<Outcome, Error> {
        let plan = self.check_current(catalog, graph)?;
        // The plan comes from this build; releases.toml is rewritten on disk.
        // A build older than the files would drop what it does not know.
        crate::source_check::ensure_source_matches(
            catalog,
            &self.migrations_directory,
            plan.migrations.iter().map(|planned| planned.original).chain(plan.remaining_development.iter().copied()),
        )?;
        let releases_path = self.migrations_directory.join(RELEASES_FILE);
        let releases_text = fs::read_to_string(&releases_path)?;
        let release = ReleaseEntry {
            name: plan.release_name.clone(),
            parent: Some(plan.parent.as_str().to_owned()),
            migrations: plan.migrations.iter().map(|planned| planned.id.clone()).collect(),
        };
        let (development, satisfies) = match plan.kind {
            SelectionKind::MainLine => (
                Some(DevelopmentEntry {
                    parent: plan.release_name.clone(),
                    migrations: plan.remaining_development.iter().map(|id| id.as_str().to_owned()).collect(),
                }),
                Vec::new(),
            ),
            SelectionKind::Backport => (
                None,
                plan.migrations
                    .iter()
                    .map(|planned| SatisfiesEntry {
                        applied_migration: planned.id.clone(),
                        makes_unnecessary: planned.original.as_str().to_owned(),
                    })
                    .collect(),
            ),
        };
        let new_releases_text = NewRelease { release, development, satisfies }
            .add_to(&releases_text)
            .map_err(|error| Error::refused(error.to_string()))?;
        let mut copies = Vec::new();
        if plan.kind == SelectionKind::Backport {
            for planned in &plan.migrations {
                let path = self.directory().join(&planned.id);
                let scanned = scan_migration_directory_at(&path)
                    .map_err(|error| Error::refused(format!("copy {}: {}", planned.id, error.problems.join("; "))))?;
                if scanned.up.pre.is_empty()
                    && scanned.up.post.is_empty()
                    && !catalog.migration(planned.original).has_code()
                {
                    return Err(Error::refused(format!("copy {} has no up files", planned.id)));
                }
                copies.push((planned.id.clone(), scanned.load()?));
            }
        }
        Ok(Outcome { releases_path, new_releases_text, copies })
    }

    /// The catalog as it would be after accepting, built in memory (for an
    /// optional verification on a database).
    pub fn resulting_catalog(
        &self,
        catalog: &MigrationCatalog,
        graph: &DependencyGraph,
    ) -> Result<MigrationCatalog, Error> {
        let outcome = self.outcome(catalog, graph)?;
        let releases =
            ReleasesFile::parse(&outcome.new_releases_text).map_err(|error| Error::refused(error.to_string()))?;
        let leak = |text: &str| -> &'static str { Box::leak(text.to_owned().into_boxed_str()) };
        let leak_list = |items: &[String]| -> &'static [&'static str] {
            Box::leak(items.iter().map(|item| leak(item)).collect::<Vec<_>>().into_boxed_slice())
        };
        let mut release_definitions: Vec<ReleaseDefinition> = releases
            .releases
            .iter()
            .map(|release| {
                ReleaseDefinition::released(
                    leak(&release.name),
                    release.parent.as_deref().map(leak),
                    leak_list(&release.migrations),
                )
            })
            .collect();
        release_definitions.push(ReleaseDefinition::development(
            leak(&releases.development.parent),
            leak_list(&releases.development.migrations),
        ));
        let satisfies: Vec<Satisfies> = releases
            .satisfies
            .iter()
            .map(|link| Satisfies {
                applied_migration: leak(&link.applied_migration),
                makes_unnecessary: leak(&link.makes_unnecessary),
            })
            .collect();
        let development = catalog.tree().development();
        let mut migrations: Vec<EmbeddedMigration> =
            catalog.migrations().iter().map(|migration| *migration.files).collect();
        for (_, loaded) in &outcome.copies {
            migrations.push(*crate::squash::leak_loaded_migration(loaded, development).files);
        }
        let definitions: Vec<MigrationDefinition> =
            catalog.migrations().iter().map(|migration| migration.definition).collect();
        Ok(MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source_directory: catalog.source_directory(),
                migrations: Box::leak(migrations.into_boxed_slice()),
                releases: Box::leak(release_definitions.into_boxed_slice()),
                satisfies: Box::leak(satisfies.into_boxed_slice()),
            },
            migration_definitions: Box::leak(definitions.into_boxed_slice()),
        })?)
    }

    /// Store a verification result in `selection.toml`.
    pub fn record_verification(&mut self, report: &VerificationReport) -> Result<(), Error> {
        self.file.verification = Some(SelectionVerification {
            passed: !report.has_failures(),
            failures: report
                .failures()
                .map(|check| match &check.outcome {
                    crate::verify::CheckOutcome::Failed(message) => format!("{}: {message}", check.name),
                    other => format!("{}: {other:?}", check.name),
                })
                .collect(),
        });
        self.write_file()
    }

    /// Make the proposal the new release: check it is current, copy backport
    /// migrations into the migrations directory, update `releases.toml`, and
    /// delete the proposal. `report` is the optional verification; a report
    /// with failures refuses.
    pub fn accept(
        self,
        catalog: &MigrationCatalog,
        graph: &DependencyGraph,
        report: Option<&VerificationReport>,
    ) -> Result<AcceptedSelection, Error> {
        if report.is_some_and(VerificationReport::has_failures) {
            return Err(Error::refused(format!(
                "the proposal for {} failed verification; nothing was changed",
                self.file.request.release_name
            )));
        }
        let outcome = self.outcome(catalog, graph)?;
        for (id, _) in &outcome.copies {
            if self.migrations_directory.join(id).exists() {
                return Err(Error::refused(format!("migration directory {id} already exists; nothing was changed")));
            }
        }
        // All or nothing: copies move into place and releases.toml is
        // replaced through a temporary file, each logged so a failure
        // halfway is undone.
        let directory = self.directory();
        let release_name = self.file.request.release_name.clone();
        let mut changes = FileChanges::default();
        let mut copied_migrations = Vec::new();
        let applied = (|| -> std::io::Result<()> {
            for (id, loaded) in &outcome.copies {
                debug_assert_eq!(&loaded.migration_id, id);
                changes.rename(&directory.join(id), &self.migrations_directory.join(id))?;
                copied_migrations.push(id.clone());
            }
            changes.replace_file(&outcome.releases_path, &outcome.new_releases_text, &directory.join(RELEASES_FILE))
        })();
        if let Err(error) = applied {
            let rolled_back = changes.roll_back();
            let _ = fs::remove_file(directory.join(RELEASES_FILE));
            return Err(match rolled_back {
                Ok(()) => Error::refused(format!(
                    "accepting the release proposal for {release_name} failed ({error}); nothing was changed"
                )),
                Err(left) => Error::refused(format!(
                    "accepting the release proposal for {release_name} failed ({error}) and could not be undone \
                     completely; fix by hand: {}",
                    left.join("; ")
                )),
            });
        }
        // The release exists now; deleting the proposal is cleanup.
        let leftover = fs::remove_dir_all(&directory)
            .err()
            .map(|error| format!("could not delete {}: {error}; delete it by hand", directory.display()));
        let _ = fs::remove_dir(self.migrations_directory.join(PROPOSALS_DIRECTORY));
        Ok(AcceptedSelection {
            release_name,
            copied_migrations,
            migrations: self.file.migrations.iter().map(|migration| migration.id.clone()).collect(),
            leftover,
        })
    }
}

/// What accepting writes.
struct Outcome {
    releases_path: PathBuf,
    new_releases_text: String,
    copies: Vec<(String, sqlx_schema_layout::LoadedMigration)>,
}

fn proposal_directory(migrations_directory: &Path, release_name: &str) -> PathBuf {
    migrations_directory.join(PROPOSALS_DIRECTORY).join(release_name)
}

impl SelectionPlan {
    /// Write the backport copy of `original` to `target`: its SQL files, and a
    /// `migration.toml` whose dependencies point at what the new release's line
    /// has (another copy, the migration itself, or the one that satisfies it).
    fn write_copy(&self, catalog: &MigrationCatalog, original: MigrationId, target: &Path) -> Result<(), Error> {
        let migration = catalog.migration(original);
        fs::create_dir_all(target)?;
        for files in [&migration.files.up, &migration.files.down] {
            for file in files.pre.iter().chain(files.post).chain(files.abort.iter()) {
                fs::write(target.join(file.file_name), file.sql)?;
            }
        }
        let lineage = catalog.tree().lineage(self.parent);
        // copy_of marks it as the same change, so it runs with the original's
        // MigrationDefinition unless the application gives it its own.
        let mut manifest =
            MigrationManifest { copy_of: Some(original.as_str().to_owned()), ..MigrationManifest::default() };
        for dependency in migration.files.depends_on {
            let renamed = if let Some(copy) =
                self.migrations.iter().find(|planned| planned.original.as_str() == dependency.migration)
            {
                copy.id.clone()
            } else if lineage.iter().any(|id| id.as_str() == dependency.migration) {
                dependency.migration.to_owned()
            } else if let Some(satisfying) = lineage.iter().find(|id| {
                catalog
                    .migrations_made_unnecessary_by(**id)
                    .iter()
                    .any(|unnecessary| unnecessary.as_str() == dependency.migration)
            }) {
                satisfying.as_str().to_owned()
            } else {
                dependency.migration.to_owned()
            };
            manifest.depends_on.push(sqlx_schema_layout::DeclaredDependency {
                migration: renamed,
                reason: dependency.reason.to_owned(),
            });
        }
        fs::write(target.join(MIGRATION_FILE), manifest.to_toml())?;
        Ok(())
    }
}
