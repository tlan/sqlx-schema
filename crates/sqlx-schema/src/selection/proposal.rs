//! Selection proposals: a planned release written to
//! `<migrations>/proposals/<release>/` for review, then accepted or rejected.
//!
//! The proposal directory holds `selection.toml` (the plan: which migrations,
//! why each was pulled in, warnings, and an optional verification result)
//! and, for a backport, one directory per copy, which the reviewer may edit.
//! `accept` plans the release again from the stored request and refuses when
//! the result differs (the catalog changed since), then moves the release's
//! migrations into `rel/<release>/` (development migrations for a main-line
//! patch, the copies for a backport) and records the release in the settings
//! file.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sqlx_schema_layout::toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, value};
use sqlx_schema_layout::{
    ChecksumEntry, CopyEntry, DeclaredDependency, LoadedMigration, MigrationDependencies, MigrationsLayout, NewRelease,
    Problems, ReleaseSettings, SatisfiesEntry, Settings, scan_migration_directory_at,
};

use super::{SelectionKind, SelectionPlan, SelectionRequest};
use crate::catalog::{CatalogDefinition, EmbeddedMigrations, MigrationCatalog};
use crate::dependencies::DependencyGraph;
use crate::error::{Error, FileContext};
use crate::file_changes::FileChanges;
use crate::migration::{EmbeddedMigration, MigrationDefinition, MigrationId};
use crate::proposal_file::{ProposalKind, ProposalLocation, ProposalReader, write_files};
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
                    checksum: catalog.migration(planned.original).checksum.to_hex(),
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
    pub fn parse(text: &str) -> Result<Self, Problems> {
        let document = text.parse::<DocumentMut>().map_err(|error| Problems::one(error.to_string()))?;
        let root = document.as_table();
        let place = "the file";
        let mut reader = ProposalReader::default();
        let kind = match reader.string(root, "kind", place).as_str() {
            "main-line" => SelectionKind::MainLine,
            "backport" => SelectionKind::Backport,
            "" => SelectionKind::MainLine, // already a problem
            other => {
                reader.problems.push(format!("{place}: unknown kind `{other}`"));
                SelectionKind::MainLine
            }
        };
        let request = SelectionRequest {
            release_name: reader.string(root, "release", place),
            parent: reader.string(root, "parent", place),
            migrations: reader.strings_at(root, "selected", place),
        };
        if document.get("migration").is_none() {
            reader.problems.push("[[migration]] tables are missing");
        }
        let migrations = reader
            .tables(&document, "migration")
            .iter()
            .enumerate()
            .map(|(index, table)| {
                let place = format!("migration {}", index + 1);
                ProposedSelectionMigration {
                    id: reader.string(table, "id", &place),
                    original: reader.string(table, "original", &place),
                    checksum: reader.string(table, "checksum", &place),
                    selected: table.get("selected").and_then(Item::as_bool).unwrap_or(false),
                    needed_by: reader.strings_at(table, "needed_by", &place),
                }
            })
            .collect();
        let verification = document.get("verification").and_then(Item::as_table).map(|table| SelectionVerification {
            passed: table.get("passed").and_then(Item::as_bool).unwrap_or(false),
            failures: reader.strings_at(table, "failures", "verification"),
        });
        let remaining_development = match kind {
            SelectionKind::MainLine => reader.strings_at(root, "remaining_development", place),
            SelectionKind::Backport => Vec::new(),
        };
        let warnings = reader.strings_at(root, "warnings", place);
        let file = SelectionFile { request, kind, migrations, remaining_development, warnings, verification };
        reader.problems.into_result(file, |problems| problems)
    }
}

/// A selection proposal on disk.
#[derive(Debug)]
pub struct SelectionProposal {
    layout: MigrationsLayout,
    file: SelectionFile,
}

/// What `accept` changed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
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
        layout: &MigrationsLayout,
        request: &SelectionRequest,
    ) -> Result<(SelectionProposal, SelectionPlan), Error> {
        let plan = SelectionPlan::plan(catalog, graph, request)?;
        // Copies are written from this build's SQL, and accept edits the
        // files on disk: both must be what this build embeds.
        crate::source_check::ensure_source_matches(
            catalog,
            layout,
            plan.migrations.iter().map(|planned| planned.original),
        )?;
        let directory = ProposalLocation::new(layout, &request.release_name, ProposalKind::Release)?.directory();
        if directory.exists() {
            return Err(Error::refused(format!(
                "{} already exists; accept or reject that proposal first",
                directory.display()
            )));
        }
        // Built under a temporary name: a failure halfway leaves nothing.
        let staged = StagedDirectory::new(&directory)?;
        if plan.kind == SelectionKind::Backport {
            for planned in &plan.migrations {
                plan.write_copy(catalog, planned.original, &staged.path().join(&planned.id))?;
            }
        }
        let file = SelectionFile::from_plan(&plan, request, catalog);
        staged.write(SELECTION_FILE, &file.to_toml())?;
        staged.finish()?;
        Ok((SelectionProposal { layout: layout.clone(), file }, plan))
    }

    /// Read the proposal for `release_name`.
    pub fn read(layout: &MigrationsLayout, release_name: &str) -> Result<SelectionProposal, Error> {
        let location = ProposalLocation::new(layout, release_name, ProposalKind::Release)?;
        let file = SelectionFile::parse(&location.read()?).map_err(|problems| location.invalid(problems))?;
        location.check_recorded_release(&file.request.release_name)?;
        Ok(SelectionProposal { layout: layout.clone(), file })
    }

    /// Delete the proposal for `release_name` (only a directory that holds a
    /// `selection.toml`).
    pub fn reject(layout: &MigrationsLayout, release_name: &str) -> Result<(), Error> {
        Self::read(layout, release_name)?.location().delete()
    }

    /// The plan as recorded.
    pub fn file(&self) -> &SelectionFile {
        &self.file
    }

    /// `<migrations>/proposals/<release>`.
    pub fn directory(&self) -> PathBuf {
        self.location().directory()
    }

    fn location(&self) -> ProposalLocation {
        ProposalLocation::validated(&self.layout, &self.file.request.release_name, ProposalKind::Release)
    }

    fn write_file(&self) -> Result<(), Error> {
        self.location().write(&self.file.to_toml())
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
        let mut plan =
            SelectionPlan::plan(catalog, graph, &self.file.request).map_err(|error| stale(error.to_string()))?;
        // A backport's copies got their ids when proposed (by the time, for
        // timestamp ids): keep those, after checking them.
        if plan.kind == SelectionKind::Backport && plan.migrations.len() == self.file.migrations.len() {
            for (planned, proposed) in plan.migrations.iter_mut().zip(&self.file.migrations) {
                self.layout.naming.order_key(&proposed.id).map_err(stale)?;
                if catalog.find_migration(&proposed.id).is_some() {
                    return Err(stale(format!("migration {} exists now", proposed.id)));
                }
                planned.id.clone_from(&proposed.id);
            }
        }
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

    /// The new settings file and the backport copies, as accepting would
    /// write them.
    fn outcome(&self, catalog: &MigrationCatalog, graph: &DependencyGraph) -> Result<Outcome, Error> {
        let plan = self.check_current(catalog, graph)?;
        // The plan comes from this build; the settings file is rewritten on
        // disk. A build older than the files would drop what it does not know.
        crate::source_check::ensure_source_matches(
            catalog,
            &self.layout,
            plan.migrations.iter().map(|planned| planned.original).chain(plan.remaining_development.iter().copied()),
        )?;
        let settings_path = self.layout.settings_path();
        let settings_text = fs::read_to_string(&settings_path).at(&settings_path)?;
        let mut copies = Vec::new();
        let mut checksums = Vec::new();
        for planned in &plan.migrations {
            let original = catalog.migration(planned.original);
            let checksum = match plan.kind {
                SelectionKind::MainLine => original.checksum,
                SelectionKind::Backport => {
                    let path = self.directory().join(&planned.id);
                    let scanned = scan_migration_directory_at(&path).map_err(|error| {
                        Error::refused(format!("copy {}: {}", planned.id, error.problems.join("; ")))
                    })?;
                    if scanned.up.pre.is_empty() && scanned.up.post.is_empty() && !original.has_code() {
                        return Err(Error::refused(format!("copy {} has no up files", planned.id)));
                    }
                    let loaded = LoadedMigration {
                        depends_on: plan.copy_dependencies(catalog, planned.original),
                        copy_of: Some(planned.original.as_str().to_owned()),
                        ..scanned.load().at(&path)?
                    };
                    // A copy runs with its original's definition (see the catalog).
                    let copy = crate::leak::loaded_migration(&loaded, original.release);
                    let checksum = crate::migration::MigrationChecksum::of(
                        copy.files,
                        &MigrationDefinition { id: copy.files.id, ..original.definition },
                    );
                    copies.push((planned.id.clone(), loaded));
                    checksum
                }
            };
            checksums.push(ChecksumEntry { migration: planned.id.clone(), checksum: checksum.to_hex() });
        }
        let new_release = NewRelease {
            release: ReleaseSettings {
                name: plan.release_name.clone(),
                parent: Some(plan.parent.as_str().to_owned()),
                checksums,
            },
            development_parent: (plan.kind == SelectionKind::MainLine).then(|| plan.release_name.clone()),
            satisfies: copies
                .iter()
                .map(|(id, loaded)| SatisfiesEntry {
                    applied_migration: id.clone(),
                    makes_unnecessary: loaded.copy_of.clone().unwrap_or_default(),
                })
                .collect(),
            copies: copies
                .iter()
                .map(|(id, loaded)| CopyEntry {
                    copy: id.clone(),
                    original: loaded.copy_of.clone().unwrap_or_default(),
                })
                .collect(),
            dependencies: copies
                .iter()
                .filter(|(_, loaded)| !loaded.depends_on.is_empty())
                .map(|(id, loaded)| MigrationDependencies {
                    migration: id.clone(),
                    depends_on: loaded.depends_on.clone(),
                })
                .collect(),
            removed_migrations: Vec::new(),
        };
        let new_settings_text = new_release
            .add_to(&settings_text)
            .map_err(|error| Error::refused(format!("{}: {}", settings_path.display(), error.problems.join("; "))))?;
        Settings::parse(&new_settings_text).map_err(|error| Error::refused(error.to_string()))?;
        Ok(Outcome { plan, settings_path, new_settings_text, copies })
    }

    /// The catalog as it would be after accepting, built in memory (for an
    /// optional verification on a database).
    pub fn resulting_catalog(
        &self,
        catalog: &MigrationCatalog,
        graph: &DependencyGraph,
    ) -> Result<MigrationCatalog, Error> {
        let outcome = self.outcome(catalog, graph)?;
        let plan = &outcome.plan;
        use crate::leak::{text as leak, texts as leak_list};
        let tree = catalog.tree();
        let ids = |migrations: &[MigrationId]| -> Vec<String> { migrations.iter().map(ToString::to_string).collect() };
        let mut release_definitions: Vec<ReleaseDefinition> = tree
            .releases()
            .iter()
            .filter(|release| release.kind == crate::release::ReleaseKind::Released)
            .map(|release| ReleaseDefinition {
                expected_schema: release.expected_schema,
                ..ReleaseDefinition::released(
                    release.name.as_str(),
                    release.parent.map(|parent| parent.as_str()),
                    leak_list(&ids(&release.migrations)),
                )
            })
            .collect();
        let new_ids: Vec<String> = plan.migrations.iter().map(|planned| planned.id.clone()).collect();
        release_definitions.push(ReleaseDefinition::released(
            leak(&plan.release_name),
            Some(plan.parent.as_str()),
            leak_list(&new_ids),
        ));
        let development = tree.release(tree.development());
        release_definitions.push(match plan.kind {
            SelectionKind::MainLine => {
                ReleaseDefinition::development(leak(&plan.release_name), leak_list(&ids(&plan.remaining_development)))
            }
            SelectionKind::Backport => ReleaseDefinition::development(
                development.parent.map_or("", |parent| parent.as_str()),
                leak_list(&ids(&development.migrations)),
            ),
        });
        let mut satisfies: Vec<Satisfies> = catalog
            .satisfies_pairs()
            .map(|(applied, unnecessary)| Satisfies {
                applied_migration: applied.as_str(),
                makes_unnecessary: unnecessary.as_str(),
            })
            .collect();
        for (id, loaded) in &outcome.copies {
            satisfies.push(Satisfies {
                applied_migration: leak(id),
                makes_unnecessary: leak(loaded.copy_of.as_deref().unwrap_or_default()),
            });
        }
        let development_name = tree.development();
        let mut migrations: Vec<EmbeddedMigration> =
            catalog.migrations().iter().map(|migration| *migration.files).collect();
        for (_, loaded) in &outcome.copies {
            migrations.push(*crate::leak::loaded_migration(loaded, development_name).files);
        }
        let definitions: Vec<MigrationDefinition> =
            catalog.migrations().iter().map(|migration| migration.definition).collect();
        Ok(MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: catalog.source().copied(),
                migrations: Box::leak(migrations.into_boxed_slice()),
                releases: Box::leak(release_definitions.into_boxed_slice()),
                satisfies: Box::leak(satisfies.into_boxed_slice()),
                released_checksums: None,
                squashed: &[],
            },
            migration_definitions: Box::leak(definitions.into_boxed_slice()),
        })?)
    }

    /// Store a verification result in `selection.toml`.
    pub fn record_verification(&mut self, report: &VerificationReport) -> Result<(), Error> {
        let verification = crate::squash::SquashVerification::from_report(report);
        self.file.verification =
            Some(SelectionVerification { passed: verification.passed, failures: verification.failures });
        self.write_file()
    }

    /// Make the proposal the new release: check it is current, move the
    /// release's migrations into `rel/<release>/`, record the release in the
    /// settings file, and delete the proposal. `verified` is the optional verification of
    /// [`SelectionProposal::resulting_catalog`]: failures refuse, and so do
    /// copies whose files changed since that catalog was built (an edit or
    /// an editor's autosave during verification would otherwise land
    /// unverified SQL).
    pub fn accept(
        self,
        catalog: &MigrationCatalog,
        graph: &DependencyGraph,
        verified: Option<&VerifiedSelection>,
    ) -> Result<AcceptedSelection, Error> {
        let release_name = self.file.request.release_name.clone();
        if verified.is_some_and(|verified| verified.report.has_failures()) {
            return Err(Error::refused(format!(
                "the proposal for {release_name} failed verification; nothing was changed"
            )));
        }
        let outcome = self.outcome(catalog, graph)?;
        if let Some(verified) = verified {
            let development = catalog.tree().development();
            let changed: Vec<&str> = outcome
                .copies
                .iter()
                .filter(|(id, loaded)| {
                    crate::proposal_file::changed_since_verified(
                        loaded,
                        verified.catalog.find_migration(id),
                        development,
                    )
                })
                .map(|(id, _)| id.as_str())
                .collect();
            if !changed.is_empty() {
                return Err(Error::refused(format!(
                    "the release proposal for {release_name} changed while it was verified ({}); run accept again",
                    changed.join(", ")
                )));
            }
        }
        let release_folder = self.layout.release_path(&release_name);
        // Main-line patch: the development migrations move; backport: the copies.
        let moves: Vec<(PathBuf, PathBuf)> = match outcome.plan.kind {
            SelectionKind::MainLine => outcome
                .plan
                .migrations
                .iter()
                .map(|planned| (self.layout.development_path().join(&planned.id), release_folder.join(&planned.id)))
                .collect(),
            SelectionKind::Backport => {
                outcome.copies.iter().map(|(id, _)| (self.directory().join(id), release_folder.join(id))).collect()
            }
        };
        for (from, to) in &moves {
            if to.exists() || !from.is_dir() {
                let problem = if to.exists() {
                    format!("{} already exists", to.display())
                } else {
                    format!("{} is missing", from.display())
                };
                return Err(Error::refused(format!("{problem}; nothing was changed")));
            }
        }
        // All or nothing: migrations move into place and the settings file
        // is replaced through a temporary file, each logged so a failure
        // halfway is undone.
        let directory = self.directory();
        let temporary_settings = directory.join(".settings.new");
        let copied_migrations: Vec<String> = outcome.copies.iter().map(|(id, _)| id.clone()).collect();
        // A verified release gets the expected schema its verification built.
        let schema_files = match verified.and_then(|verified| verified.report.built_schema(&release_name)) {
            Some(built) => {
                let settings = sqlx_schema_layout::Settings::parse(&outcome.new_settings_text)
                    .map_err(|error| Error::refused(error.problems.join("; ")))?;
                crate::release_cut::expected_schema_files(&self.layout, &release_name, &settings.schema, built)?
            }
            None => Vec::new(),
        };
        FileChanges::apply_all_or_nothing(
            &format!("accepting the release proposal for {release_name}"),
            |changes| {
                for (from, to) in &moves {
                    changes.rename(from, to)?;
                }
                for (path, text) in &schema_files {
                    changes.create_file(path, text)?;
                }
                changes.replace_file(&outcome.settings_path, &outcome.new_settings_text, &temporary_settings)
            },
            || {
                let _ = fs::remove_file(&temporary_settings);
                let _ = fs::remove_dir(&release_folder);
            },
        )?;
        // The release exists now; deleting the proposal is cleanup.
        let leftover = self.location().delete_after_accept();
        Ok(AcceptedSelection {
            release_name,
            copied_migrations,
            migrations: self.file.migrations.iter().map(|migration| migration.id.clone()).collect(),
            leftover,
        })
    }
}

/// A proposal's [`SelectionProposal::resulting_catalog`] and the result of
/// verifying it, for [`SelectionProposal::accept`].
#[derive(Debug)]
pub struct VerifiedSelection {
    /// The catalog that was verified.
    pub catalog: Arc<MigrationCatalog>,
    /// The verification's result.
    pub report: VerificationReport,
}

/// What accepting writes.
struct Outcome {
    plan: SelectionPlan,
    settings_path: PathBuf,
    new_settings_text: String,
    copies: Vec<(String, LoadedMigration)>,
}

impl SelectionPlan {
    /// Write the backport copy of `original` to `target`: its SQL files.
    fn write_copy(&self, catalog: &MigrationCatalog, original: MigrationId, target: &Path) -> Result<(), Error> {
        let migration = catalog.migration(original);
        write_files(
            target,
            [&migration.files.up, &migration.files.down]
                .into_iter()
                .flat_map(|files| files.pre.iter().chain(files.post).chain(files.abort.iter()))
                .map(|file| (file.file_name, file.sql)),
        )
    }

    /// The declared dependencies of the copy of `original`: the original's,
    /// pointing at what the new release's line has (another copy, the
    /// migration itself, or the one that satisfies it).
    fn copy_dependencies(&self, catalog: &MigrationCatalog, original: MigrationId) -> Vec<DeclaredDependency> {
        let lineage = catalog.tree().lineage(self.parent);
        catalog
            .migration(original)
            .files
            .depends_on
            .iter()
            .map(|dependency| {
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
                DeclaredDependency { migration: renamed, reason: dependency.reason.to_owned() }
            })
            .collect()
    }
}

impl std::fmt::Display for AcceptedSelection {
    /// The release with its migrations, and the copies made.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "release {} added with {}", self.release_name, self.migrations.join(", "))?;
        if !self.copied_migrations.is_empty() {
            write!(formatter, "\ncopied:  {}", self.copied_migrations.join(", "))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_file_reports_every_problem() {
        let text = "kind = \"sideways\"\nrelease = 3\nselected = \"0001_a\"\n[[migration]]\nid = \"a\"\n";
        let error = SelectionFile::parse(text).unwrap_err().join("; ");
        for expected in [
            "unknown kind `sideways`",
            "`release` must be a string",
            "`parent` must be a string",
            "`selected` must be an array of strings",
            "migration 1: `original` must be a string",
            "migration 1: `needed_by` must be an array of strings",
            "`warnings` must be an array of strings",
        ] {
            assert!(error.contains(expected), "missing {expected:?} in {error}");
        }
    }
}
