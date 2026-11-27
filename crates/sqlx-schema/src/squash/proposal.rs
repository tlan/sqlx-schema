//! Squash proposals on disk, for review before a release cut.
//!
//! `squash propose` writes `migrations/proposals/<release>/`: one directory
//! per merged migration (`up.pre.sql`, `down.pre.sql`) and
//! [`PROPOSAL_FILE`], which records what the proposal replaces and how it
//! was verified. The developer may edit the merged SQL, or add, rename and
//! remove files following the usual layout. `squash accept` reads the
//! directories back, verifies them again, and only then changes
//! `migrations/`; `squash reject` deletes the proposal.

use std::fs;
use std::path::{Path, PathBuf};

use sqlx_schema_layout::toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, value};
use sqlx_schema_layout::{LoadedMigration, Problems};
use sqlx_schema_layout::{PROPOSALS_DIRECTORY, RELEASES_FILE, cut_release, scan_migration_directory_at};

use crate::catalog::MigrationCatalog;
use crate::error::Error;
use crate::file_changes::FileChanges;
use crate::migration::{Direction, Migration, MigrationChecksum, MigrationId};
use crate::source_check::ensure_source_matches;
use crate::squash::draft::{DraftMigration, ExecutableSquash, SquashDraft, SquashPlanner, leak_loaded_migration};
use crate::staging::StagedDirectory;
use crate::verify::{CheckOutcome, VerificationReport};

/// Where `accept` moves merged-away development migrations, inside the
/// proposal directory, until the release is cut.
const REPLACED_DIRECTORY: &str = ".replaced";

/// Name of the file describing a proposal, inside its directory.
pub const PROPOSAL_FILE: &str = "proposal.toml";

/// The contents of [`PROPOSAL_FILE`].
///
/// ```toml
/// release = "R4"
/// base_release = "R3"
///
/// [[replaced]]
/// migration = "dev_0001_add_phone"
/// checksum = "9f86d0…"
///
/// [[migration]]
/// id = "r4_0001_squashed"
/// merged_from = ["dev_0001_add_phone", "dev_0002_phone_index"]
///
/// [[migration]]
/// id = "dev_0003_backfill"
/// kept = "has Rust code"
///
/// [verification]
/// passed = true
/// failures = []
/// warnings = []
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalFile {
    /// The release the proposal becomes.
    pub release_name: String,
    /// The release it builds on: the main head when it was proposed.
    pub base_release: String,
    /// The development migrations it replaces, in order, with their
    /// checksums when proposed, so a proposal made before development
    /// changed is refused.
    pub replaced_migrations: Vec<ReplacedMigration>,
    /// The new release's migrations in run order.
    pub migrations: Vec<ProposedMigration>,
    /// The last verification of the proposal; `None` before the first.
    pub verification: Option<ProposalVerification>,
}

/// A development migration a proposal replaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplacedMigration {
    /// The migration id.
    pub id: String,
    /// Its checksum as lowercase hex.
    pub checksum: String,
}

/// One migration of a proposed release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProposedMigration {
    /// A new migration, stored in the proposal directory under its id.
    Merged {
        /// The new migration id.
        id: String,
        /// The development migrations it was merged from (for the reader;
        /// every replaced migration that is not kept is removed on accept).
        merged_from: Vec<String>,
    },
    /// A development migration that stays as it is.
    Kept {
        /// The migration id.
        id: String,
        /// Why it was not merged.
        reason: String,
    },
}

impl ProposedMigration {
    /// The migration's id in the new release.
    pub fn id(&self) -> &str {
        match self {
            ProposedMigration::Merged { id, .. } | ProposedMigration::Kept { id, .. } => id,
        }
    }
}

/// The outcome of verifying a proposal, as recorded in [`PROPOSAL_FILE`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProposalVerification {
    /// No check failed.
    pub passed: bool,
    /// `<check>: <message>` for every failed check.
    pub failures: Vec<String>,
    /// `<check>: <message>` for every warning.
    pub warnings: Vec<String>,
}

impl ProposalVerification {
    /// Summarise a verification report.
    pub fn from_report(report: &VerificationReport) -> Self {
        let mut verification = ProposalVerification { passed: !report.has_failures(), ..Default::default() };
        for check in report.checks() {
            match &check.outcome {
                CheckOutcome::Passed => {}
                CheckOutcome::Warning(message) => verification.warnings.push(format!("{}: {message}", check.name)),
                CheckOutcome::Failed(message) => verification.failures.push(format!("{}: {message}", check.name)),
            }
        }
        verification
    }
}

impl ProposalFile {
    /// The file describing `draft` as the proposal for `release_name`.
    fn from_draft(release_name: &str, draft: &SquashDraft, catalog: &MigrationCatalog) -> Self {
        ProposalFile {
            release_name: release_name.to_owned(),
            base_release: draft.base_release.to_string(),
            replaced_migrations: draft
                .replaced_migrations
                .iter()
                .map(|id| ReplacedMigration {
                    id: id.to_string(),
                    checksum: checksum_hex(&catalog.migration(*id).checksum),
                })
                .collect(),
            migrations: draft
                .migrations
                .iter()
                .map(|migration| match migration {
                    DraftMigration::Merged { id, source_migrations, .. } => ProposedMigration::Merged {
                        id: id.clone(),
                        merged_from: source_migrations.iter().map(ToString::to_string).collect(),
                    },
                    DraftMigration::Kept { migration, reason } => {
                        ProposedMigration::Kept { id: migration.to_string(), reason: reason.clone() }
                    }
                })
                .collect(),
            verification: None,
        }
    }
}

impl ProposalFile {
    /// The file's text. It is regenerated on every write, so comments added
    /// by hand are not kept; edit the SQL files instead.
    pub fn to_toml(&self) -> String {
        let strings = |items: &[String]| value(items.iter().map(String::as_str).collect::<Array>());
        let mut document = DocumentMut::new();
        document["release"] = value(self.release_name.as_str());
        document["base_release"] = value(self.base_release.as_str());

        let mut replaced = ArrayOfTables::new();
        for migration in &self.replaced_migrations {
            let mut table = Table::new();
            table["migration"] = value(migration.id.as_str());
            table["checksum"] = value(migration.checksum.as_str());
            replaced.push(table);
        }
        document["replaced"] = Item::ArrayOfTables(replaced);

        let mut migrations = ArrayOfTables::new();
        for migration in &self.migrations {
            let mut table = Table::new();
            table["id"] = value(migration.id());
            match migration {
                ProposedMigration::Merged { merged_from, .. } => table["merged_from"] = strings(merged_from),
                ProposedMigration::Kept { reason, .. } => table["kept"] = value(reason.as_str()),
            }
            migrations.push(table);
        }
        document["migration"] = Item::ArrayOfTables(migrations);

        if let Some(verification) = &self.verification {
            let mut table = Table::new();
            table["passed"] = value(verification.passed);
            table["failures"] = strings(&verification.failures);
            table["warnings"] = strings(&verification.warnings);
            document["verification"] = Item::Table(table);
        }
        format!(
            "# Squash proposal for release {}, written by `squash propose`.\n\
             # Review and edit the SQL in the migration directories next to this file,\n\
             # then run `squash accept {}` (verifies again) or `squash reject {}`.\n\n{document}",
            self.release_name, self.release_name, self.release_name
        )
    }

    /// Parse the file's text, reporting every problem at once.
    pub fn parse(text: &str) -> Result<Self, Vec<String>> {
        let document: DocumentMut = text.parse().map_err(|error| vec![format!("not valid TOML: {error}")])?;
        let mut reader = ProposalReader::default();
        let release_name = reader.string(document.as_table(), "release", "the file");
        let base_release = reader.string(document.as_table(), "base_release", "the file");

        let mut replaced_migrations = Vec::new();
        for (index, table) in reader.tables(&document, "replaced").iter().enumerate() {
            let place = format!("[[replaced]] #{}", index + 1);
            replaced_migrations.push(ReplacedMigration {
                id: reader.string(table, "migration", &place),
                checksum: reader.string(table, "checksum", &place),
            });
        }

        let mut migrations = Vec::new();
        for (index, table) in reader.tables(&document, "migration").iter().enumerate() {
            let place = format!("[[migration]] #{}", index + 1);
            let id = reader.string(table, "id", &place);
            match (table.get("merged_from"), table.get("kept")) {
                (Some(merged_from), None) => {
                    let merged_from = reader.strings(merged_from, "merged_from", &place);
                    migrations.push(ProposedMigration::Merged { id, merged_from });
                }
                (None, Some(kept)) => match kept.as_str() {
                    Some(reason) => migrations.push(ProposedMigration::Kept { id, reason: reason.to_owned() }),
                    None => reader.problems.push(format!("{place}: `kept` must be a string")),
                },
                _ => reader.problems.push(format!("{place}: needs exactly one of `merged_from` and `kept`")),
            }
        }

        let verification = document.get("verification").map(|item| {
            let place = "[verification]";
            let passed = item.get("passed").and_then(Item::as_bool).unwrap_or_else(|| {
                reader.problems.push(format!("{place}: `passed` must be true or false"));
                false
            });
            let failures = item.get("failures").map(|failures| reader.strings(failures, "failures", place));
            let warnings = item.get("warnings").map(|warnings| reader.strings(warnings, "warnings", place));
            ProposalVerification {
                passed,
                failures: failures.unwrap_or_default(),
                warnings: warnings.unwrap_or_default(),
            }
        });

        let file = ProposalFile { release_name, base_release, replaced_migrations, migrations, verification };
        reader.problems.into_result(file, |problems| problems)
    }
}

/// Reads the values of a [`PROPOSAL_FILE`], collecting what is wrong.
#[derive(Default)]
struct ProposalReader {
    problems: Problems,
}

impl ProposalReader {
    /// The string at `key` of `table`; empty (and a problem) when missing.
    fn string(&mut self, table: &Table, key: &str, place: &str) -> String {
        match table.get(key).and_then(Item::as_str) {
            Some(text) => text.to_owned(),
            None => {
                self.problems.push(format!("{place}: `{key}` must be a string"));
                String::new()
            }
        }
    }

    /// The array of strings in `item`; empty (and a problem) when it is not one.
    fn strings(&mut self, item: &Item, key: &str, place: &str) -> Vec<String> {
        let strings = item.as_array().and_then(|array| {
            array.iter().map(|element| element.as_str().map(str::to_owned)).collect::<Option<Vec<String>>>()
        });
        strings.unwrap_or_else(|| {
            self.problems.push(format!("{place}: `{key}` must be an array of strings"));
            Vec::new()
        })
    }

    /// The `[[key]]` tables of `document`; none when absent.
    fn tables(&mut self, document: &DocumentMut, key: &str) -> Vec<Table> {
        match document.get(key) {
            None => Vec::new(),
            Some(item) => match item.as_array_of_tables() {
                Some(tables) => tables.iter().cloned().collect(),
                None => {
                    self.problems.push(format!("`{key}` must be written as [[{key}]] tables"));
                    Vec::new()
                }
            },
        }
    }
}

fn checksum_hex(checksum: &MigrationChecksum) -> String {
    checksum.as_bytes().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A squash proposal directory, `<migrations>/proposals/<release>/`.
#[derive(Clone, Debug)]
pub struct SquashProposal {
    migrations_directory: PathBuf,
    file: ProposalFile,
}

/// The file changes of an accepted squash, planned before any is made.
struct SquashCut {
    releases_path: PathBuf,
    new_releases_text: String,
    added_migrations: Vec<String>,
    removed_migrations: Vec<String>,
}

impl SquashCut {
    /// What would make the changes fail: a merged migration's target that
    /// exists, or a replaced development migration that is missing.
    fn obstacles(&self, migrations_directory: &Path) -> Vec<String> {
        let existing = self
            .added_migrations
            .iter()
            .map(|id| migrations_directory.join(id))
            .filter(|target| target.exists())
            .map(|target| format!("{} already exists", target.display()));
        let missing = self
            .removed_migrations
            .iter()
            .map(|id| migrations_directory.join(id))
            .filter(|source| !source.is_dir())
            .map(|source| format!("development migration directory {} is missing", source.display()));
        existing.chain(missing).collect()
    }
}

/// What [`SquashProposal::accept`] changed in the migrations directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcceptedSquash {
    /// The new release.
    pub release_name: String,
    /// Merged migration directories moved into the migrations directory.
    pub added_migrations: Vec<String>,
    /// Development migration directories deleted because they were merged.
    pub removed_migrations: Vec<String>,
    /// Cleanup that failed after the release was cut (the proposal
    /// directory could not be deleted); the release itself is complete.
    pub leftover: Option<String>,
}

impl SquashProposal {
    /// Plan a squash of the development release into `release_name` and
    /// write it as a proposal under `migrations_directory`. Merged
    /// migrations get ids `<migration_prefix>_<position>_squashed`.
    ///
    /// The proposal is not verified yet; verify
    /// [`SquashProposal::executable`] and call
    /// [`SquashProposal::record_verification`].
    pub fn create(
        catalog: &MigrationCatalog,
        migrations_directory: &Path,
        release_name: &str,
        migration_prefix: &str,
    ) -> Result<(SquashProposal, SquashDraft), Error> {
        let directory = Self::check_can_propose(catalog, migrations_directory, release_name)?;
        let draft = SquashPlanner::plan(catalog, migration_prefix);
        for migration in &draft.migrations {
            if let DraftMigration::Merged { id, .. } = migration {
                check_new_migration_id(catalog, migrations_directory, id)?;
            }
        }
        let file = ProposalFile::from_draft(release_name, &draft, catalog);

        // Built under a temporary name: a failure halfway leaves nothing.
        let staged = StagedDirectory::new(&directory)?;
        for files in draft.migrations.iter().filter_map(DraftMigration::merged_files) {
            write_migration_directory(&staged.path().join(&files.migration_id), &files)?;
        }
        fs::write(staged.path().join(PROPOSAL_FILE), file.to_toml())?;
        staged.finish()?;
        let proposal = SquashProposal { migrations_directory: migrations_directory.to_owned(), file };
        Ok((proposal, draft))
    }

    /// Refuse a squash that cannot be proposed, before anything is written:
    /// a bad or existing release name, nothing to squash, a pending proposal,
    /// or files on disk that differ from this build (the proposal is written
    /// from its SQL). Returns the proposal directory.
    fn check_can_propose(
        catalog: &MigrationCatalog,
        migrations_directory: &Path,
        release_name: &str,
    ) -> Result<PathBuf, Error> {
        check_release_name(release_name)?;
        if catalog.find_release(release_name).is_some() {
            return Err(Error::refused(format!("release {release_name} already exists")));
        }
        let tree = catalog.tree();
        let development = tree.release(tree.development());
        if development.migrations.is_empty() {
            return Err(Error::refused("the development release has no migrations to squash"));
        }
        let directory = proposal_directory(migrations_directory, release_name);
        if directory.exists() {
            return Err(Error::refused(format!(
                "{} already exists; accept or reject that proposal first",
                directory.display()
            )));
        }
        ensure_source_matches(catalog, migrations_directory, development.migrations.clone())?;
        Ok(directory)
    }

    /// Read the proposal for `release_name` from `migrations_directory`.
    pub fn read(migrations_directory: &Path, release_name: &str) -> Result<SquashProposal, Error> {
        check_release_name(release_name)?;
        let path = proposal_directory(migrations_directory, release_name).join(PROPOSAL_FILE);
        let text = fs::read_to_string(&path).map_err(|error| {
            Error::refused(format!("no squash proposal for {release_name}: cannot read {}: {error}", path.display()))
        })?;
        let file = ProposalFile::parse(&text)
            .map_err(|problems| Error::refused(format!("{} is invalid: {}", path.display(), problems.join("; "))))?;
        if file.release_name != release_name {
            return Err(Error::refused(format!(
                "{} is for release {}, not {release_name}",
                path.display(),
                file.release_name
            )));
        }
        Ok(SquashProposal { migrations_directory: migrations_directory.to_owned(), file })
    }

    /// Delete the proposal for `release_name`. Refuses a directory without
    /// [`PROPOSAL_FILE`], so nothing but a proposal is ever deleted.
    pub fn reject(migrations_directory: &Path, release_name: &str) -> Result<(), Error> {
        let proposal = SquashProposal::read(migrations_directory, release_name)?;
        fs::remove_dir_all(proposal.directory())?;
        remove_proposals_directory_if_empty(migrations_directory);
        Ok(())
    }

    /// The proposal's description.
    pub fn file(&self) -> &ProposalFile {
        &self.file
    }

    /// `<migrations>/proposals/<release>/`.
    pub fn directory(&self) -> PathBuf {
        proposal_directory(&self.migrations_directory, &self.file.release_name)
    }

    /// The proposal as runnable migrations, read from its directory as it is
    /// now (with the developer's edits).
    ///
    /// Refuses a proposal that no longer fits `catalog`: the main head or
    /// the development migrations (ids, order or contents) changed since it
    /// was proposed. Also refuses directories that do not follow the
    /// migration layout, unlisted directories, and merged migrations that
    /// default settings cannot run (no up files, or abort files).
    pub fn executable(&self, catalog: &MigrationCatalog) -> Result<ExecutableSquash, Error> {
        let tree = catalog.tree();
        let out_of_date = |reason: String| {
            Error::refused(format!(
                "the squash proposal for {} is out of date: {reason}; reject it and propose again",
                self.file.release_name
            ))
        };
        if tree.main_head().as_str() != self.file.base_release {
            return Err(out_of_date(format!(
                "it builds on {} but the main head is now {}",
                self.file.base_release,
                tree.main_head()
            )));
        }
        let development: Vec<&Migration> =
            tree.release(tree.development()).migrations.iter().map(|id| catalog.migration(*id)).collect();
        let current: Vec<ReplacedMigration> = development
            .iter()
            .map(|migration| ReplacedMigration {
                id: migration.id.to_string(),
                checksum: checksum_hex(&migration.checksum),
            })
            .collect();
        if current.iter().map(|migration| &migration.id).ne(self.file.replaced_migrations.iter().map(|m| &m.id)) {
            return Err(out_of_date("the development migrations changed".to_owned()));
        }
        let changed: Vec<&str> = current
            .iter()
            .zip(&self.file.replaced_migrations)
            .filter(|(now, then)| now.checksum != then.checksum)
            .map(|(now, _)| now.id.as_str())
            .collect();
        if !changed.is_empty() {
            return Err(out_of_date(format!("development migrations were edited: {}", changed.join(", "))));
        }
        // Something may have made a merged source unmergeable since, e.g. a
        // backport now names it in a satisfies link.
        for proposed in &self.file.migrations {
            let ProposedMigration::Merged { merged_from, .. } = proposed else { continue };
            for source in merged_from {
                let Some(migration) = development.iter().find(|migration| migration.id.as_str() == source) else {
                    continue;
                };
                if let Some(reason) = SquashPlanner::reason_to_keep(catalog, migration) {
                    return Err(out_of_date(format!("{source} can no longer be merged: it {reason}")));
                }
            }
        }

        let mut problems = self.migration_list_problems(catalog);
        problems.extend(self.directory_entry_problems()?.into_vec());
        if !problems.is_empty() {
            return Err(self.invalid(problems.into_vec()));
        }

        let release = tree.development();
        let mut migrations = Vec::new();
        for proposed in &self.file.migrations {
            match proposed {
                ProposedMigration::Kept { id, .. } => {
                    let migration = development.iter().find(|migration| migration.id.as_str() == id);
                    migrations.push(**migration.expect("checked: kept migrations are replaced migrations"));
                }
                ProposedMigration::Merged { id, .. } => {
                    let scanned = scan_migration_directory_at(&self.directory().join(id))
                        .map_err(|error| self.invalid(error.problems))?;
                    let migration = leak_loaded_migration(&scanned.load()?, release);
                    problems.extend(merged_migration_problems(&migration));
                    migrations.push(migration);
                }
            }
        }
        if !problems.is_empty() {
            return Err(self.invalid(problems.into_vec()));
        }
        let replaced_migrations = development.iter().map(|migration| migration.id).collect();
        Ok(ExecutableSquash { base_release: tree.main_head(), replaced_migrations, migrations })
    }

    /// Store the outcome of verifying [`SquashProposal::executable`] in
    /// [`PROPOSAL_FILE`].
    pub fn record_verification(&mut self, report: &VerificationReport) -> Result<(), Error> {
        self.file.verification = Some(ProposalVerification::from_report(report));
        self.write_file()
    }

    /// Make the proposal the new release, given `report` from verifying
    /// [`SquashProposal::executable`] with no failures:
    ///
    /// 1. move the merged migration directories into the migrations directory,
    /// 2. move the merged-away development migration directories out of the
    ///    way (into the proposal directory),
    /// 3. append the release to `releases.toml` and move development onto it,
    /// 4. delete the proposal (with what was moved out of the way).
    ///
    /// First it checks that the migrations directory matches `catalog` (the
    /// build), so a stale binary never edits newer files. Steps 1-3 are undone
    /// if one of them fails, and the error then says nothing was changed only
    /// when that is true. Rebuild afterwards, and `stamp` databases that ran the
    /// development migrations.
    pub fn accept(
        self,
        catalog: &MigrationCatalog,
        verified: &ExecutableSquash,
        report: &VerificationReport,
    ) -> Result<AcceptedSquash, Error> {
        let release_name = self.file.release_name.clone();
        if report.has_failures() {
            return Err(Error::refused(format!(
                "the squash proposal for {release_name} failed verification; fix it or reject it"
            )));
        }
        // What lands must be what was verified: an edit (or an editor's
        // autosave) during verification would otherwise ship unverified SQL.
        let changed = self.changed_since_verified(catalog, verified)?;
        if !changed.is_empty() {
            return Err(Error::refused(format!(
                "the squash proposal for {release_name} changed while it was verified ({}); run accept again",
                changed.join(", ")
            )));
        }
        let cut = self.plan_cut(catalog)?;
        self.apply_cut(&cut)?;
        // The release is cut; what remains is cleanup.
        let directory = self.directory();
        let leftover = fs::remove_dir_all(&directory)
            .err()
            .map(|error| format!("could not delete {}: {error}; delete it by hand", directory.display()));
        remove_proposals_directory_if_empty(&self.migrations_directory);
        Ok(AcceptedSquash {
            release_name,
            added_migrations: cut.added_migrations,
            removed_migrations: cut.removed_migrations,
            leftover,
        })
    }

    /// The merged migrations whose files on disk differ from the ones in
    /// `verified` (the proposal as it was verified).
    fn changed_since_verified(
        &self,
        catalog: &MigrationCatalog,
        verified: &ExecutableSquash,
    ) -> Result<Vec<String>, Error> {
        let release = catalog.tree().development();
        let mut changed = Vec::new();
        for proposed in &self.file.migrations {
            let ProposedMigration::Merged { id, .. } = proposed else { continue };
            let scanned = scan_migration_directory_at(&self.directory().join(id))
                .map_err(|error| self.invalid(error.problems))?;
            let now = leak_loaded_migration(&scanned.load()?, release);
            let then = verified.migrations.iter().find(|migration| migration.id.as_str() == id.as_str());
            if then.is_none_or(|then| then.checksum != now.checksum) {
                changed.push(id.clone());
            }
        }
        Ok(changed)
    }

    /// What accepting changes, checked before anything is changed: the new
    /// `releases.toml`, the merged migrations that move into place and the
    /// development migrations they replace.
    fn plan_cut(&self, catalog: &MigrationCatalog) -> Result<SquashCut, Error> {
        let tree = catalog.tree();
        ensure_source_matches(
            catalog,
            &self.migrations_directory,
            tree.release(tree.development()).migrations.clone(),
        )?;
        let releases_path = self.migrations_directory.join(RELEASES_FILE);
        let releases_text = fs::read_to_string(&releases_path)
            .map_err(|error| Error::refused(format!("cannot read {}: {error}", releases_path.display())))?;
        let new_migrations: Vec<String> =
            self.file.migrations.iter().map(|migration| migration.id().to_owned()).collect();
        let new_releases_text = cut_release(&releases_text, &self.file.release_name, &new_migrations)
            .map_err(|error| Error::refused(format!("{}: {}", releases_path.display(), error.problems.join("; "))))?;
        let added_migrations: Vec<String> = self
            .file
            .migrations
            .iter()
            .filter_map(|migration| match migration {
                ProposedMigration::Merged { id, .. } => Some(id.clone()),
                ProposedMigration::Kept { .. } => None,
            })
            .collect();
        let removed_migrations: Vec<String> = self
            .file
            .replaced_migrations
            .iter()
            .map(|migration| migration.id.clone())
            .filter(|id| !new_migrations.contains(id))
            .collect();
        let cut = SquashCut { releases_path, new_releases_text, added_migrations, removed_migrations };
        let problems = cut.obstacles(&self.migrations_directory);
        if !problems.is_empty() {
            return Err(Error::refused(format!("cannot accept the squash proposal: {}", problems.join("; "))));
        }
        Ok(cut)
    }

    /// Move the merged migrations in and the replaced ones aside, and replace
    /// `releases.toml`; on failure, undo everything done so far.
    fn apply_cut(&self, cut: &SquashCut) -> Result<(), Error> {
        let directory = self.directory();
        let replaced_directory = directory.join(REPLACED_DIRECTORY);
        let mut changes = FileChanges::default();
        let applied = (|| -> std::io::Result<()> {
            for id in &cut.added_migrations {
                changes.rename(&directory.join(id), &self.migrations_directory.join(id))?;
            }
            for id in &cut.removed_migrations {
                changes.rename(&self.migrations_directory.join(id), &replaced_directory.join(id))?;
            }
            changes.replace_file(&cut.releases_path, &cut.new_releases_text, &directory.join(RELEASES_FILE))
        })();
        let Err(error) = applied else { return Ok(()) };
        let rolled_back = changes.roll_back();
        // Helpers of the attempt; harmless when they do not exist.
        let _ = fs::remove_dir(&replaced_directory);
        let _ = fs::remove_file(directory.join(RELEASES_FILE));
        let release_name = &self.file.release_name;
        Err(match rolled_back {
            Ok(()) => Error::refused(format!(
                "accepting the squash proposal for {release_name} failed ({error}); nothing was changed"
            )),
            Err(left) => Error::refused(format!(
                "accepting the squash proposal for {release_name} failed ({error}) and could not be undone \
                 completely; fix by hand: {}",
                left.join("; ")
            )),
        })
    }

    fn write_file(&self) -> Result<(), Error> {
        Ok(fs::write(self.directory().join(PROPOSAL_FILE), self.file.to_toml())?)
    }

    fn invalid(&self, problems: Vec<String>) -> Error {
        Error::refused(format!(
            "the squash proposal for {} is invalid:\n  - {}",
            self.file.release_name,
            problems.join("\n  - ")
        ))
    }

    /// Every replaced migration is either kept or merged away; ids are
    /// unique and merged ids are new.
    fn migration_list_problems(&self, catalog: &MigrationCatalog) -> Problems {
        let mut problems = Problems::new();
        let replaced: Vec<&str> = self.file.replaced_migrations.iter().map(|migration| migration.id.as_str()).collect();
        let mut seen = Vec::new();
        for proposed in &self.file.migrations {
            let id = proposed.id();
            if seen.contains(&id) {
                problems.push(format!("migration {id} is listed twice"));
            }
            seen.push(id);
            match proposed {
                ProposedMigration::Kept { .. } if !replaced.contains(&id) => {
                    problems.push(format!("kept migration {id} is not a development migration"));
                }
                ProposedMigration::Merged { .. } => {
                    if let Err(error) = check_new_migration_id(catalog, &self.migrations_directory, id) {
                        problems.push(error.to_string());
                    }
                }
                ProposedMigration::Kept { .. } => {}
            }
        }
        if self.file.migrations.is_empty() {
            problems.push("the proposed release has no migrations");
        }
        problems
    }

    /// The proposal directory holds [`PROPOSAL_FILE`] and exactly the
    /// merged migrations' directories.
    fn directory_entry_problems(&self) -> Result<Problems, Error> {
        let mut problems = Problems::new();
        let merged: Vec<&str> = self
            .file
            .migrations
            .iter()
            .filter(|migration| matches!(migration, ProposedMigration::Merged { .. }))
            .map(ProposedMigration::id)
            .collect();
        let mut names = Vec::new();
        for entry in fs::read_dir(self.directory())? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == PROPOSAL_FILE {
                continue;
            }
            if !entry.path().is_dir() || !merged.contains(&name.as_str()) {
                problems.push(format!(
                    "`{name}` is not a merged migration listed in {PROPOSAL_FILE}; add it there or remove it"
                ));
            }
            names.push(name);
        }
        for id in merged {
            if !names.iter().any(|name| name == id) {
                problems.push(format!("merged migration {id} has no directory"));
            }
        }
        Ok(problems)
    }
}

/// Merged migrations run with default settings: one transaction, no code,
/// not abortable.
fn merged_migration_problems(migration: &Migration) -> Vec<String> {
    let mut problems = Vec::new();
    let id = migration.id;
    if migration.files.up.has_no_work_files() {
        problems.push(format!("merged migration {id} has no up.pre or up.post files"));
    }
    for direction in [Direction::Up, Direction::Down] {
        if migration.direction_files(direction).abort.is_some() {
            problems.push(format!(
                "merged migration {id} has {direction}.abort.sql, but merged migrations are not abortable"
            ));
        }
    }
    problems
}

/// A merged migration id must not clash with the catalog or the directory.
pub(crate) fn check_new_migration_id(
    catalog: &MigrationCatalog,
    migrations_directory: &Path,
    id: &str,
) -> Result<(), Error> {
    if !MigrationId::is_valid(id) {
        return Err(Error::refused(format!("migration id `{id}` may only contain lowercase letters, digits and `_`")));
    }
    if catalog.find_migration(id).is_some() || migrations_directory.join(id).exists() {
        return Err(Error::refused(format!("migration {id} already exists; choose another --migration-prefix")));
    }
    Ok(())
}

/// Release names become directory names, so they are restricted to
/// letters, digits, `_` and `-`.
/// Windows device names (`NUL`, `COM1`, …) are refused on every platform,
/// so a migrations directory stays usable when checked out on Windows.
pub(crate) fn check_release_name(release_name: &str) -> Result<(), Error> {
    let valid = !release_name.is_empty()
        && release_name.chars().all(|character| character.is_ascii_alphanumeric() || "_-".contains(character));
    if !valid {
        return Err(Error::refused(format!(
            "release name `{release_name}` may only contain letters, digits, `_` and `-`"
        )));
    }
    if is_windows_device_name(release_name) {
        return Err(Error::refused(format!("release name `{release_name}` is a reserved device name on Windows")));
    }
    Ok(())
}

/// `CON`, `PRN`, `AUX`, `NUL`, `COM0`-`COM9` and `LPT0`-`LPT9`, in any case.
/// (With an extension they are reserved too, but release names have none.)
fn is_windows_device_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    match name.as_bytes() {
        b"CON" | b"PRN" | b"AUX" | b"NUL" => true,
        [b'C', b'O', b'M', digit] | [b'L', b'P', b'T', digit] => digit.is_ascii_digit(),
        _ => false,
    }
}

pub(crate) fn proposal_directory(migrations_directory: &Path, release_name: &str) -> PathBuf {
    migrations_directory.join(PROPOSALS_DIRECTORY).join(release_name)
}

pub(crate) fn remove_proposals_directory_if_empty(migrations_directory: &Path) {
    // Fails harmlessly when other proposals remain.
    let _ = fs::remove_dir(migrations_directory.join(PROPOSALS_DIRECTORY));
}

/// Write a merged migration as a directory: its SQL files and, when it has
/// declared dependencies, its `migration.toml`.
fn write_migration_directory(directory: &Path, files: &LoadedMigration) -> Result<(), Error> {
    fs::create_dir(directory)?;
    for direction in [&files.up, &files.down] {
        for file in direction.pre.iter().chain(&direction.post).chain(&direction.abort) {
            fs::write(directory.join(&file.file_name), &file.sql)?;
        }
    }
    if !files.depends_on.is_empty() {
        let manifest =
            sqlx_schema_layout::MigrationManifest { depends_on: files.depends_on.clone(), ..Default::default() };
        fs::write(directory.join(sqlx_schema_layout::MIGRATION_FILE), manifest.to_toml())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example_file() -> ProposalFile {
        ProposalFile {
            release_name: "R4".to_owned(),
            base_release: "R3".to_owned(),
            replaced_migrations: vec![
                ReplacedMigration { id: "dev_a".to_owned(), checksum: "aa".to_owned() },
                ReplacedMigration { id: "dev_b".to_owned(), checksum: "bb".to_owned() },
                ReplacedMigration { id: "dev_c".to_owned(), checksum: "cc".to_owned() },
            ],
            migrations: vec![
                ProposedMigration::Merged {
                    id: "r4_0001_squashed".to_owned(),
                    merged_from: vec!["dev_a".to_owned(), "dev_b".to_owned()],
                },
                ProposedMigration::Kept { id: "dev_c".to_owned(), reason: "has Rust code".to_owned() },
            ],
            verification: Some(ProposalVerification {
                passed: false,
                failures: vec!["squash: \"quoted\" message".to_owned()],
                warnings: vec![],
            }),
        }
    }

    #[test]
    fn proposal_file_round_trips() {
        let file = example_file();
        let text = file.to_toml();
        assert!(text.starts_with("# Squash proposal for release R4"), "{text}");
        assert_eq!(ProposalFile::parse(&text).unwrap(), file);

        let unverified = ProposalFile { verification: None, ..example_file() };
        assert_eq!(ProposalFile::parse(&unverified.to_toml()).unwrap(), unverified);
    }

    #[test]
    fn proposal_file_reports_every_problem() {
        let text =
            "release = 4\n[[migration]]\nid = \"x\"\n[[migration]]\nid = \"y\"\nmerged_from = [1]\nkept = \"z\"\n";
        let problems = ProposalFile::parse(text).unwrap_err();
        assert_eq!(
            problems,
            vec![
                "the file: `release` must be a string",
                "the file: `base_release` must be a string",
                "[[migration]] #1: needs exactly one of `merged_from` and `kept`",
                "[[migration]] #2: needs exactly one of `merged_from` and `kept`",
            ]
        );
    }

    #[test]
    fn release_names_cannot_escape_the_proposals_directory() {
        for name in ["../R4", "R4/x", "", ".", "R 4"] {
            assert!(check_release_name(name).is_err(), "{name:?}");
        }
        assert!(check_release_name("R4p1").is_ok());
        assert!(check_release_name("2027-01_hotfix").is_ok());
    }

    #[test]
    fn release_names_cannot_be_windows_device_names() {
        for name in ["NUL", "nul", "Con", "PRN", "aux", "COM1", "com9", "LPT3", "lpt0"] {
            assert!(check_release_name(name).is_err(), "{name:?}");
        }
        for name in ["NULL", "CONSOLE", "COM", "COM10", "LPT", "R1", "AUX2"] {
            assert!(check_release_name(name).is_ok(), "{name:?}");
        }
    }
}
