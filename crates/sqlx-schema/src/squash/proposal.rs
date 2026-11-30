//! Squash proposals on disk, for review before the development migrations
//! are replaced.
//!
//! `squash propose` writes `migrations/proposals/development/`: one
//! directory per merged migration (`up.pre.sql`, `down.pre.sql`) and
//! [`SQUASH_FILE`], which records what the proposal replaces, how the
//! replacement is to be recorded, and how it was verified. The developer may
//! edit the merged SQL, or add, rename and remove files following the usual
//! layout. `squash accept` reads the directories back, verifies them again,
//! and only then replaces the merged development migrations in `dev/` and
//! records what each merged migration replaced in the settings file's
//! `[squashed]` (unless the record is `none`); `squash reject` deletes the
//! proposal.

use std::fs;
use std::path::PathBuf;

use sqlx_schema_layout::code::{CodeDirectory, declared_module};
use sqlx_schema_layout::settings::DEVELOPMENT_RELEASE_NAME;
use sqlx_schema_layout::toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, Value, value};
use sqlx_schema_layout::{
    ChecksumEntry, DeclaredDependency, LoadedMigration, MigrationDependencies, MigrationsLayout, Problems, RecordKind,
    ReplacedMigrations, SettingsEditor, SquashRecord, scan_migration_directory_at,
};

use crate::catalog::MigrationCatalog;
use crate::error::{Error, FileContext};
use crate::file_changes::FileChanges;
use crate::migration::{Direction, Migration};
use crate::proposal_file::{ProposalKind, ProposalLocation, ProposalReader, write_files};
use crate::release::ReleaseName;
use crate::source_check::ensure_source_matches;
use crate::squash::draft::{DraftMigration, ExecutableSquash, MergedCode, SquashDraft, merged_migration};
use crate::staging::StagedDirectory;
use crate::verify::{CheckOutcome, VerificationReport};

/// Where `accept` moves merged-away development migrations, inside the
/// proposal directory, until the squash is complete.
const REPLACED_DIRECTORY: &str = ".replaced";

/// Name of the file describing a proposal, inside its directory.
pub const SQUASH_FILE: &str = "squash.toml";

/// Folder of a proposal holding the generated code files of merged
/// migrations with code (`code/m<id>/mod.rs`).
const CODE_FOLDER: &str = "code";

/// The contents of [`SQUASH_FILE`].
///
/// ```toml
/// base_release = "R3"
/// record = "hash+ids"
///
/// [[replaced]]
/// migration = "0010_add_phone"
/// checksum = "9f86d0…"
///
/// [[migration]]
/// id = "0010_squashed"
/// merged_from = ["0010_add_phone", "0011_phone_index"]
/// depends_on = [{ on = "0004_split_name", reason = "..." }]   # optional
///
/// [[migration]]
/// id = "0012_backfill"
/// kept = "has Rust code"
///
/// [verification]
/// passed = true
/// failures = []
/// warnings = []
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SquashFile {
    /// The release the development migrations build on when proposed; empty
    /// before the first release.
    pub base_release: String,
    /// How accepting records what each merged migration replaced.
    pub record: RecordKind,
    /// The development migrations it replaces, in order, with their
    /// checksums when proposed, so a proposal made before development
    /// changed is refused.
    pub replaced_migrations: Vec<ReplacedMigration>,
    /// The new development migrations in run order.
    pub migrations: Vec<ProposedMigration>,
    /// The last verification of the proposal; `None` before the first.
    pub verification: Option<SquashVerification>,
}

/// A development migration a proposal replaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplacedMigration {
    /// The migration id.
    pub id: String,
    /// Its checksum as lowercase hex.
    pub checksum: String,
}

/// One migration of the squashed development migrations.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProposedMigration {
    /// A new migration, stored in the proposal directory under its id.
    Merged {
        /// The new migration id.
        id: String,
        /// The development migrations it was merged from (every replaced
        /// migration that is not kept is removed on accept).
        merged_from: Vec<String>,
        /// Its declared dependencies, recorded in the settings file on accept.
        depends_on: Vec<DeclaredDependency>,
        /// The originals whose code it runs (its generated code file is
        /// `code/m<id>/mod.rs` in the proposal).
        code_of: Vec<String>,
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
    /// The migration's id.
    pub fn id(&self) -> &str {
        match self {
            ProposedMigration::Merged { id, .. } | ProposedMigration::Kept { id, .. } => id,
        }
    }
}

/// The outcome of verifying a proposal, as recorded in [`SQUASH_FILE`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SquashVerification {
    /// No check failed.
    pub passed: bool,
    /// `<check>: <message>` for every failed check.
    pub failures: Vec<String>,
    /// `<check>: <message>` for every warning.
    pub warnings: Vec<String>,
}

impl SquashVerification {
    /// Summarise a verification report.
    pub fn from_report(report: &VerificationReport) -> Self {
        let mut verification = SquashVerification { passed: !report.has_failures(), ..Default::default() };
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

fn record_name(record: RecordKind) -> &'static str {
    match record {
        RecordKind::None => "none",
        RecordKind::Hash => "hash",
        RecordKind::HashAndIds => "hash+ids",
    }
}

impl SquashFile {
    /// The file describing `draft`.
    fn from_draft(draft: &SquashDraft, record: RecordKind, catalog: &MigrationCatalog) -> Self {
        SquashFile {
            base_release: draft.base_release.map(|release| release.to_string()).unwrap_or_default(),
            record,
            replaced_migrations: draft
                .replaced_migrations
                .iter()
                .map(|id| ReplacedMigration { id: id.to_string(), checksum: catalog.migration(*id).checksum.to_hex() })
                .collect(),
            migrations: draft
                .migrations
                .iter()
                .map(|migration| match migration {
                    DraftMigration::Merged { id, source_migrations, depends_on, code, .. } => {
                        ProposedMigration::Merged {
                            id: id.clone(),
                            merged_from: source_migrations.iter().map(ToString::to_string).collect(),
                            depends_on: depends_on.clone(),
                            code_of: code
                                .iter()
                                .flat_map(|code| code.code_of.iter().map(ToString::to_string))
                                .collect(),
                        }
                    }
                    DraftMigration::Kept { migration, reason } => {
                        ProposedMigration::Kept { id: migration.to_string(), reason: reason.clone() }
                    }
                })
                .collect(),
            verification: None,
        }
    }

    /// The file's text. It is regenerated on every write, so comments added
    /// by hand are not kept; edit the SQL files instead.
    pub fn to_toml(&self) -> String {
        let strings = |items: &[String]| value(items.iter().map(String::as_str).collect::<Array>());
        let mut document = DocumentMut::new();
        document["base_release"] = value(self.base_release.as_str());
        document["record"] = value(record_name(self.record));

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
                ProposedMigration::Merged { merged_from, depends_on, code_of, .. } => {
                    table["merged_from"] = strings(merged_from);
                    if !code_of.is_empty() {
                        table["code_of"] = strings(code_of);
                    }
                    if !depends_on.is_empty() {
                        let list: Array = depends_on
                            .iter()
                            .map(|dependency| {
                                let mut entry = InlineTable::new();
                                entry.insert("on", dependency.migration.as_str().into());
                                entry.insert("reason", dependency.reason.as_str().into());
                                Value::InlineTable(entry)
                            })
                            .collect();
                        table["depends_on"] = value(list);
                    }
                }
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
            "# Squash proposal for the development migrations, written by `squash propose`.\n\
             # Review and edit the SQL in the migration directories next to this file,\n\
             # then run `squash accept` (verifies again) or `squash reject`.\n\n{document}"
        )
    }

    /// Parse the file's text, reporting every problem at once.
    pub fn parse(text: &str) -> Result<Self, Problems> {
        let document: DocumentMut = text.parse().map_err(|error| vec![format!("not valid TOML: {error}")])?;
        let mut reader = ProposalReader::default();
        let base_release = reader.string(document.as_table(), "base_release", "the file");
        let record_text = reader.string(document.as_table(), "record", "the file");
        let record = RecordKind::parse(&record_text).unwrap_or_else(|| {
            reader.problems.push("the file: `record` must be \"hash\", \"hash+ids\" or \"none\"");
            RecordKind::Hash
        });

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
                    let depends_on =
                        table.get("depends_on").map_or_else(Vec::new, |item| reader.dependencies(item, &place));
                    let code_of =
                        table.get("code_of").map_or_else(Vec::new, |item| reader.strings(item, "code_of", &place));
                    migrations.push(ProposedMigration::Merged { id, merged_from, depends_on, code_of });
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
            SquashVerification {
                passed,
                failures: failures.unwrap_or_default(),
                warnings: warnings.unwrap_or_default(),
            }
        });

        let file = SquashFile { base_release, record, replaced_migrations, migrations, verification };
        reader.problems.into_result(file, |problems| problems)
    }
}

/// A squash proposal directory, `<migrations>/proposals/development/`.
#[derive(Clone, Debug)]
pub struct SquashProposal {
    layout: MigrationsLayout,
    file: SquashFile,
}

/// The file changes of an accepted squash, planned before any is made.
struct SquashChanges {
    settings_path: PathBuf,
    new_settings_text: String,
    /// Code files moving: (from, to).
    code_moves: Vec<(PathBuf, PathBuf)>,
    /// The module file (`src/migrations/mod.rs` or `src/migrations.rs`) and its new text, when code moves.
    new_module_text: Option<(PathBuf, String)>,
    /// Merged migrations, moved from the proposal into the development folder.
    added_migrations: Vec<String>,
    /// Merged-away development migrations, moved out of the way.
    removed_migrations: Vec<String>,
}

/// How accepting changes the code files: (from, to) moves, and the new
/// text of `src/migrations/mod.rs`.
struct CodeChanges {
    moves: Vec<(PathBuf, PathBuf)>,
    /// The module file and its new text.
    module_text: Option<(PathBuf, String)>,
}

/// What [`SquashProposal::accept`] changed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AcceptedSquash {
    /// Merged migrations added to the development folder.
    pub added_migrations: Vec<String>,
    /// Development migrations deleted because they were merged.
    pub removed_migrations: Vec<String>,
    /// How what they replaced was recorded.
    pub record: RecordKind,
    /// Cleanup that failed afterwards (the proposal directory could not be
    /// deleted); the squash itself is complete.
    pub leftover: Option<String>,
}

/// How to squash the development migrations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SquashRequest {
    /// How to record what each merged migration replaced, so databases that
    /// ran the replaced migrations (lab setups) are recognised: `Hash`
    /// reveals nothing about them, `HashAndIds` names them (better error
    /// messages), `None` records nothing (such databases need `stamp`).
    pub record: RecordKind,
}

/// A proposal's [`SquashProposal::executable`] and the result of verifying
/// it, for [`SquashProposal::accept`].
#[derive(Debug)]
pub struct VerifiedSquash {
    /// What was verified.
    pub executable: ExecutableSquash,
    /// The verification's result.
    pub report: VerificationReport,
}

impl SquashProposal {
    /// Plan a squash of the development migrations as `request` says and
    /// write it as a proposal in the migration set of `layout`.
    ///
    /// The proposal is not verified yet; verify
    /// [`SquashProposal::executable`] and call
    /// [`SquashProposal::record_verification`].
    pub fn create(
        catalog: &MigrationCatalog,
        layout: &MigrationsLayout,
        request: &SquashRequest,
    ) -> Result<(SquashProposal, SquashDraft), Error> {
        let directory = Self::check_can_propose(catalog, layout)?;
        let draft = SquashDraft::plan(catalog);
        if !draft.migrations.iter().any(|migration| matches!(migration, DraftMigration::Merged { .. })) {
            return Err(Error::refused("no development migrations can be merged (each has a reason to stay)"));
        }
        for migration in &draft.migrations {
            if let DraftMigration::Merged { id, .. } = migration {
                check_new_migration_id(catalog, layout, id)?;
            }
        }
        let file = SquashFile::from_draft(&draft, request.record, catalog);

        // Built under a temporary name: a failure halfway leaves nothing.
        let staged = StagedDirectory::new(&directory)?;
        for files in draft.migrations.iter().filter_map(DraftMigration::merged_files) {
            write_migration_directory(&staged.path().join(&files.migration_id), &files)?;
        }
        for migration in &draft.migrations {
            if let (DraftMigration::Merged { id, source_migrations, .. }, Some(code)) =
                (migration, migration.merged_code())
            {
                let code_directory = staged.path().join(CODE_FOLDER).join(format!("m{id}"));
                write_files(&code_directory, [("mod.rs", code.code_file(id, source_migrations).as_str())])?;
            }
        }
        staged.write(SQUASH_FILE, &file.to_toml())?;
        staged.finish()?;
        let proposal = SquashProposal { layout: layout.clone(), file };
        Ok((proposal, draft))
    }

    /// Refuse a squash that cannot be proposed, before anything is written:
    /// nothing to squash, a pending proposal, or files on disk that differ
    /// from this build (the proposal is written from its SQL). Returns the
    /// proposal directory.
    fn check_can_propose(catalog: &MigrationCatalog, layout: &MigrationsLayout) -> Result<PathBuf, Error> {
        let tree = catalog.tree();
        let development = tree.release(tree.development());
        if development.migrations.len() < 2 {
            return Err(Error::refused("there are fewer than two development migrations; nothing to squash"));
        }
        let directory = Self::location(layout).directory();
        if directory.exists() {
            return Err(Error::refused(format!(
                "{} already exists; accept or reject that proposal first",
                directory.display()
            )));
        }
        ensure_source_matches(catalog, layout, development.migrations.clone())?;
        Ok(directory)
    }

    fn location(layout: &MigrationsLayout) -> ProposalLocation {
        // `development` is no release name, so it never clashes with a release proposal.
        ProposalLocation::validated(layout, DEVELOPMENT_RELEASE_NAME, ProposalKind::Squash)
    }

    /// Read the squash proposal of the migration set of `layout`.
    pub fn read(layout: &MigrationsLayout) -> Result<SquashProposal, Error> {
        let location = Self::location(layout);
        let file = SquashFile::parse(&location.read()?).map_err(|problems| location.invalid(problems))?;
        Ok(SquashProposal { layout: layout.clone(), file })
    }

    /// Delete the squash proposal. Refuses a directory without
    /// [`SQUASH_FILE`], so nothing but a proposal is ever deleted.
    pub fn reject(layout: &MigrationsLayout) -> Result<(), Error> {
        SquashProposal::read(layout)?;
        Self::location(layout).delete()
    }

    /// The proposal's description.
    pub fn file(&self) -> &SquashFile {
        &self.file
    }

    /// `<migrations>/proposals/development/`.
    pub fn directory(&self) -> PathBuf {
        Self::location(&self.layout).directory()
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
        let development: Vec<&Migration> =
            tree.release(tree.development()).migrations.iter().map(|id| catalog.migration(*id)).collect();
        self.check_current(catalog, &development)?;
        let mut problems = self.migration_list_problems(catalog);
        problems.extend(self.directory_entry_problems()?);
        if !problems.is_empty() {
            return Err(self.invalid(problems));
        }
        let migrations = self.load_proposed_migrations(catalog, &development, tree.development())?;
        let replaced_migrations = development.iter().map(|migration| migration.id).collect();
        Ok(ExecutableSquash { base_release: tree.release(tree.development()).parent, replaced_migrations, migrations })
    }

    /// Refuse a proposal that no longer fits `catalog`: another main head,
    /// other or edited development migrations (`development`), or a merged
    /// source that can no longer be merged.
    fn check_current(&self, catalog: &MigrationCatalog, development: &[&Migration]) -> Result<(), Error> {
        let tree = catalog.tree();
        let out_of_date = |reason: String| {
            Error::refused(format!("the squash proposal is out of date: {reason}; reject it and propose again"))
        };
        let base = tree.release(tree.development()).parent.map(|release| release.to_string()).unwrap_or_default();
        if base != self.file.base_release {
            return Err(out_of_date(format!(
                "it builds on `{}` but development now builds on `{base}`",
                self.file.base_release
            )));
        }
        let current: Vec<ReplacedMigration> = development
            .iter()
            .map(|migration| ReplacedMigration { id: migration.id.to_string(), checksum: migration.checksum.to_hex() })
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
                if let Some(reason) = SquashDraft::reason_to_keep(catalog, migration) {
                    return Err(out_of_date(format!("{source} can no longer be merged: it {reason}")));
                }
            }
        }
        Ok(())
    }

    /// The proposal's migrations in run order: kept ones from `development`,
    /// merged ones read from their directories (as the developer left them).
    fn load_proposed_migrations(
        &self,
        catalog: &MigrationCatalog,
        development: &[&Migration],
        release: ReleaseName,
    ) -> Result<Vec<Migration>, Error> {
        let mut problems = Problems::new();
        let mut migrations = Vec::new();
        for proposed in &self.file.migrations {
            match proposed {
                ProposedMigration::Kept { id, .. } => {
                    match development.iter().find(|migration| migration.id.as_str() == id) {
                        Some(migration) => migrations.push(**migration),
                        None => problems.push(format!("kept migration {id} is not a development migration")),
                    }
                }
                ProposedMigration::Merged { id, depends_on, .. } => {
                    let directory = self.directory().join(id);
                    let scanned =
                        scan_migration_directory_at(&directory).map_err(|error| self.invalid(error.problems))?;
                    let loaded = LoadedMigration { depends_on: depends_on.clone(), ..scanned.load().at(&directory)? };
                    let code = self.merged_code(catalog, proposed)?;
                    let migration = merged_migration(catalog, &loaded, code.as_ref(), release);
                    problems.extend(merged_migration_problems(&migration));
                    migrations.push(migration);
                }
            }
        }
        problems.into_result(migrations, |problems| self.invalid(problems))
    }

    /// The code of merged migration `proposed`, as the build plans it now
    /// (the code runs the originals' code, which only the build has). Refuses
    /// a proposal whose recorded `code_of` differs, or whose generated code
    /// file was edited (edit it after accepting, and verify again).
    fn merged_code(
        &self,
        catalog: &MigrationCatalog,
        proposed: &ProposedMigration,
    ) -> Result<Option<MergedCode>, Error> {
        let ProposedMigration::Merged { id, merged_from, code_of, .. } = proposed else { return Ok(None) };
        if code_of.is_empty() {
            return Ok(None);
        }
        let draft = SquashDraft::plan(catalog);
        let planned = draft.migrations.iter().find(|migration| migration.id() == id.as_str());
        let code = planned
            .and_then(DraftMigration::merged_code)
            .cloned()
            .filter(|code| code.code_of.iter().map(ToString::to_string).eq(code_of.iter().cloned()));
        let Some(code) = code else {
            return Err(self.invalid(Problems::one(format!(
                "merged migration {id} no longer runs the code of {}; reject the proposal and propose again",
                code_of.join(", ")
            ))));
        };
        let sources: Vec<crate::migration::MigrationId> = merged_from
            .iter()
            .filter_map(|source| catalog.find_migration(source))
            .map(|migration| migration.id)
            .collect();
        let path = self.directory().join(CODE_FOLDER).join(format!("m{id}")).join("mod.rs");
        let written = fs::read_to_string(&path).at(&path)?;
        if written != code.code_file(id, &sources) {
            return Err(self.invalid(Problems::one(format!(
                "{} was edited; the merged code is verified as generated: edit it after accepting",
                path.display()
            ))));
        }
        Ok(Some(code))
    }

    /// Store the outcome of verifying [`SquashProposal::executable`] in
    /// [`SQUASH_FILE`].
    pub fn record_verification(&mut self, report: &VerificationReport) -> Result<(), Error> {
        self.file.verification = Some(SquashVerification::from_report(report));
        self.write_file()
    }

    /// Replace the development migrations as proposed, given `verified`: the
    /// verification of [`SquashProposal::executable`], with no failures:
    ///
    /// 1. move the merged-away development migrations out of the way (into
    ///    the proposal directory),
    /// 2. move the merged migrations into the development folder,
    /// 3. declare the merged migrations' dependencies and record what each
    ///    replaced in the settings file,
    /// 4. delete the proposal (with what was moved out of the way).
    ///
    /// First it checks that the migration set matches `catalog` (the build),
    /// so a stale binary never edits newer files. Steps 1-3 are undone if one
    /// of them fails, and the error then says nothing was changed only when
    /// that is true.
    pub fn accept(self, catalog: &MigrationCatalog, verified: &VerifiedSquash) -> Result<AcceptedSquash, Error> {
        if verified.report.has_failures() {
            return Err(Error::refused("the squash proposal failed verification; fix it or reject it"));
        }
        // What lands must be what was verified: an edit (or an editor's
        // autosave) during verification would otherwise ship unverified SQL.
        let changed = self.changed_since_verified(catalog, &verified.executable)?;
        if !changed.is_empty() {
            return Err(Error::refused(format!(
                "the squash proposal changed while it was verified ({}); run accept again",
                changed.join(", ")
            )));
        }
        let changes = self.plan_changes(catalog, &verified.executable)?;
        self.apply_changes(&changes)?;
        // The squash is complete; what remains is cleanup.
        let leftover = Self::location(&self.layout).delete_after_accept();
        Ok(AcceptedSquash {
            added_migrations: changes.added_migrations,
            removed_migrations: changes.removed_migrations,
            record: self.file.record,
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
            let ProposedMigration::Merged { id, depends_on, .. } = proposed else { continue };
            let directory = self.directory().join(id);
            let scanned = scan_migration_directory_at(&directory).map_err(|error| self.invalid(error.problems))?;
            let then = verified.migrations.iter().find(|migration| migration.id.as_str() == id.as_str());
            let loaded = LoadedMigration { depends_on: depends_on.clone(), ..scanned.load().at(&directory)? };
            if crate::proposal_file::changed_since_verified(&loaded, then, release) {
                changed.push(id.clone());
            }
        }
        Ok(changed)
    }

    /// Everything this squash merged away: the one fingerprint that stands
    /// for all its merged migrations together.
    fn squash_fingerprint(&self) -> String {
        let checksum_of = |id: &str| {
            self.file
                .replaced_migrations
                .iter()
                .find(|replaced| replaced.id == id)
                .map(|replaced| replaced.checksum.clone())
                .unwrap_or_default()
        };
        let all: Vec<(String, String)> = self
            .file
            .migrations
            .iter()
            .filter_map(|migration| match migration {
                ProposedMigration::Merged { merged_from, .. } => Some(merged_from),
                ProposedMigration::Kept { .. } => None,
            })
            .flatten()
            .map(|source| (source.clone(), checksum_of(source)))
            .collect();
        crate::migration::fingerprint(all.iter().map(|(id, checksum)| (id.as_str(), checksum.as_str())))
    }

    /// What each merged migration replaced, as `self.file.record` says to
    /// record it. With `hash`, the merged migrations of one squash share one
    /// fingerprint of everything merged away: a database that ran them all
    /// is recognised as having run every merged migration.
    fn squash_records(&self) -> Vec<SquashRecord> {
        let checksum_of = |id: &str| {
            self.file
                .replaced_migrations
                .iter()
                .find(|replaced| replaced.id == id)
                .map(|replaced| replaced.checksum.clone())
        };
        let merged: Vec<(&String, &Vec<String>)> = self
            .file
            .migrations
            .iter()
            .filter_map(|migration| match migration {
                ProposedMigration::Merged { id, merged_from, .. } => Some((id, merged_from)),
                ProposedMigration::Kept { .. } => None,
            })
            .collect();
        let squash_fingerprint = self.squash_fingerprint();
        match self.file.record {
            RecordKind::None => Vec::new(),
            RecordKind::HashAndIds => merged
                .into_iter()
                .map(|(id, merged_from)| SquashRecord {
                    squash: Some(squash_fingerprint.clone()),
                    checksum: None,
                    squashed_into: None,
                    in_development: false,
                    migration: id.clone(),
                    replaced: ReplacedMigrations::Migrations(
                        merged_from
                            .iter()
                            .map(|source| ChecksumEntry {
                                migration: source.clone(),
                                checksum: checksum_of(source).unwrap_or_default(),
                            })
                            .collect(),
                    ),
                })
                .collect(),
            RecordKind::Hash => merged
                .into_iter()
                .map(|(id, _)| SquashRecord {
                    migration: id.clone(),
                    replaced: ReplacedMigrations::Hash(squash_fingerprint.clone()),
                    squash: None,
                    checksum: None,
                    squashed_into: None,
                    in_development: false,
                })
                .collect(),
        }
    }

    /// What accepting changes, checked before anything is changed.
    fn plan_changes(&self, catalog: &MigrationCatalog, verified: &ExecutableSquash) -> Result<SquashChanges, Error> {
        let tree = catalog.tree();
        ensure_source_matches(catalog, &self.layout, tree.release(tree.development()).migrations.clone())?;
        let settings_path = self.layout.settings_path();
        let settings_text = fs::read_to_string(&settings_path).at(&settings_path)?;
        let settings_error =
            |problems: &Problems| Error::refused(format!("{}: {}", settings_path.display(), problems.join("; ")));
        let mut editor = SettingsEditor::new(&settings_text).map_err(|error| settings_error(&error.problems))?;
        let new_migrations: Vec<String> =
            self.file.migrations.iter().map(|migration| migration.id().to_owned()).collect();
        let removed_migrations: Vec<String> = self
            .file
            .replaced_migrations
            .iter()
            .map(|migration| migration.id.clone())
            .filter(|id| !new_migrations.contains(id))
            .collect();
        let squash_fingerprint = self.squash_fingerprint();
        for removed in &removed_migrations {
            // A migration an earlier squash made keeps that squash's record,
            // so databases that ran its originals are followed through this
            // squash too (unless this squash records nothing to follow on to).
            if self.file.record != RecordKind::None
                && let Some(migration) = catalog.find_migration(removed)
            {
                let checksum = migration.checksum.to_hex();
                let token = crate::migration::migration_token(removed, &checksum);
                editor.keep_squash_record(removed, &checksum, &token, &squash_fingerprint);
            }
            editor.remove_migration(removed);
        }
        let mut added_migrations = Vec::new();
        for migration in &self.file.migrations {
            if let ProposedMigration::Merged { id, depends_on, .. } = migration {
                if !verified.migrations.iter().any(|verified| verified.id.as_str() == id.as_str()) {
                    return Err(Error::refused(format!("`{id}` was not verified")));
                }
                added_migrations.push(id.clone());
                if !depends_on.is_empty() {
                    editor.add_dependencies(&MigrationDependencies {
                        migration: id.clone(),
                        depends_on: depends_on.clone(),
                    });
                }
            }
        }
        for record in self.squash_records() {
            editor.add_squash_record(&record);
        }
        let new_settings_text = editor.finish().map_err(|error| settings_error(&error.problems))?;
        let CodeChanges { moves: code_moves, module_text: new_module_text } = self.code_changes()?;
        let changes = SquashChanges {
            settings_path,
            new_settings_text,
            code_moves,
            new_module_text,
            added_migrations,
            removed_migrations,
        };
        let development = self.layout.development_path();
        let mut problems = Problems::new();
        for id in &changes.added_migrations {
            if development.join(id).exists() {
                problems.push(format!("{} already exists", development.join(id).display()));
            }
        }
        for id in &changes.removed_migrations {
            if !development.join(id).is_dir() {
                problems.push(format!("development migration directory {} is missing", development.join(id).display()));
            }
        }
        if !problems.is_empty() {
            return Err(Error::refused(format!("cannot accept the squash proposal: {}", problems.join("; "))));
        }
        Ok(changes)
    }

    /// For merged migrations with code: each original's code file
    /// (`src/migrations/m<original>.rs` or `m<original>/`) moves into the
    /// merged migration's code folder `src/migrations/m<id>/`, the generated
    /// `mod.rs` joins it, and `src/migrations/mod.rs` declares `m<id>` instead.
    fn code_changes(&self) -> Result<CodeChanges, Error> {
        let code = CodeDirectory::in_crate(&self.layout.crate_directory);
        let code_directory = &code.directory;
        let mut moves = Vec::new();
        let mut removed_modules = Vec::new();
        let mut added_modules = Vec::new();
        for proposed in &self.file.migrations {
            let ProposedMigration::Merged { id, code_of, .. } = proposed else { continue };
            if code_of.is_empty() {
                continue;
            }
            let merged_folder = code_directory.join(format!("m{id}"));
            if merged_folder.exists() {
                return Err(Error::refused(format!("{} already exists", merged_folder.display())));
            }
            for original in code_of {
                let Some(from) = code.code_of(original) else {
                    return Err(Error::refused(format!(
                        "the code file of {original} (src/migrations/m{original}.rs) is not there to move"
                    )));
                };
                let to = merged_folder.join(from.file_name().unwrap_or_default());
                moves.push((from, to));
                removed_modules.push(format!("m{original}"));
            }
            moves.push((
                self.directory().join(CODE_FOLDER).join(format!("m{id}")).join("mod.rs"),
                merged_folder.join("mod.rs"),
            ));
            added_modules.push(format!("m{id}"));
        }
        if moves.is_empty() {
            return Ok(CodeChanges { moves, module_text: None });
        }
        let module_file = code.module_file();
        let text = fs::read_to_string(&module_file).at(&module_file)?;
        let mut lines: Vec<String> = text
            .lines()
            .filter(|line| {
                declared_module(line).is_none_or(|module| !removed_modules.iter().any(|removed| removed == module))
            })
            .map(str::to_owned)
            .collect();
        lines.extend(added_modules.iter().map(|module| format!("pub mod {module};")));
        Ok(CodeChanges { moves, module_text: Some((module_file, lines.join("\n") + "\n")) })
    }

    /// Move the replaced migrations aside and the merged ones in, and
    /// replace the settings file; on failure, undo everything done so far.
    fn apply_changes(&self, changes: &SquashChanges) -> Result<(), Error> {
        let directory = self.directory();
        let replaced_directory = directory.join(REPLACED_DIRECTORY);
        let development = self.layout.development_path();
        let temporary_settings = directory.join(".settings.new");
        FileChanges::apply_all_or_nothing(
            "accepting the squash proposal",
            |file_changes| {
                for id in &changes.removed_migrations {
                    file_changes.rename(&development.join(id), &replaced_directory.join(id))?;
                }
                for id in &changes.added_migrations {
                    file_changes.rename(&directory.join(id), &development.join(id))?;
                }
                for (from, to) in &changes.code_moves {
                    file_changes.rename(from, to)?;
                }
                if let Some((module_file, text)) = &changes.new_module_text {
                    file_changes.replace_file(module_file, text, &directory.join(".mod.rs.new"))?;
                }
                file_changes.replace_file(&changes.settings_path, &changes.new_settings_text, &temporary_settings)
            },
            // Helpers of the attempt; harmless when they do not exist. The
            // merged code folders the moves created are left empty by the
            // undo, and would block a retry.
            || {
                let _ = fs::remove_dir(&replaced_directory);
                let _ = fs::remove_file(&temporary_settings);
                for (_, to) in &changes.code_moves {
                    if let Some(folder) = to.parent() {
                        let _ = fs::remove_dir(folder);
                    }
                }
            },
        )
    }

    fn write_file(&self) -> Result<(), Error> {
        Self::location(&self.layout).write(&self.file.to_toml())
    }

    fn invalid(&self, problems: Problems) -> Error {
        Error::refused(format!("the squash proposal is invalid:\n  - {}", problems.join("\n  - ")))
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
                    if let Err(error) = check_new_migration_id(catalog, &self.layout, id) {
                        problems.push(error.to_string());
                    }
                }
                ProposedMigration::Kept { .. } => {}
            }
        }
        if self.file.migrations.is_empty() {
            problems.push("the proposal has no migrations");
        }
        problems
    }

    /// The proposal directory holds [`SQUASH_FILE`] and exactly the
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
        let directory = self.directory();
        for entry in fs::read_dir(&directory).at(&directory)? {
            let entry = entry.at(&directory)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == SQUASH_FILE || name == CODE_FOLDER {
                continue;
            }
            if !entry.path().is_dir() || !merged.contains(&name.as_str()) {
                problems.push(format!(
                    "`{name}` is not a merged migration listed in {SQUASH_FILE}; add it there or remove it"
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
fn merged_migration_problems(migration: &Migration) -> Problems {
    let mut problems = Problems::new();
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

/// A merged migration id must follow the naming scheme and be new.
pub(crate) fn check_new_migration_id(
    catalog: &MigrationCatalog,
    layout: &MigrationsLayout,
    id: &str,
) -> Result<(), Error> {
    layout.naming.order_key(id).map_err(Error::refused)?;
    if catalog.find_migration(id).is_some() {
        return Err(Error::refused(format!("migration {id} already exists; rename it in the proposal")));
    }
    Ok(())
}

/// Write a merged migration's SQL files as a directory.
fn write_migration_directory(directory: &std::path::Path, files: &LoadedMigration) -> Result<(), Error> {
    let sql = [&files.up, &files.down]
        .into_iter()
        .flat_map(|direction| direction.pre.iter().chain(&direction.post).chain(&direction.abort))
        .map(|file| (file.file_name.as_str(), file.sql.as_str()));
    write_files(directory, sql)
}

impl std::fmt::Display for AcceptedSquash {
    /// What was added and removed, and how it was recorded.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let record = match self.record {
            RecordKind::None => "not recorded: databases that ran them need `stamp`",
            RecordKind::Hash => "recorded as a fingerprint",
            RecordKind::HashAndIds => "recorded with their ids",
        };
        write!(
            formatter,
            "development migrations squashed\nadded:   {}\nremoved: {} ({record})",
            self.added_migrations.join(", "),
            self.removed_migrations.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example_file() -> SquashFile {
        SquashFile {
            base_release: "R3".to_owned(),
            record: RecordKind::HashAndIds,
            replaced_migrations: vec![
                ReplacedMigration { id: "0010_a".to_owned(), checksum: "aa".to_owned() },
                ReplacedMigration { id: "0011_b".to_owned(), checksum: "bb".to_owned() },
                ReplacedMigration { id: "0012_c".to_owned(), checksum: "cc".to_owned() },
            ],
            migrations: vec![
                ProposedMigration::Merged {
                    id: "0010_squashed".to_owned(),
                    merged_from: vec!["0010_a".to_owned(), "0011_b".to_owned()],
                    depends_on: vec![DeclaredDependency {
                        migration: "0004_x".to_owned(),
                        reason: "reads x".to_owned(),
                    }],
                    code_of: vec!["0011_b".to_owned()],
                },
                ProposedMigration::Kept { id: "0012_c".to_owned(), reason: "has Rust code".to_owned() },
            ],
            verification: Some(SquashVerification {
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
        assert!(text.starts_with("# Squash proposal for the development migrations"), "{text}");
        assert_eq!(SquashFile::parse(&text).unwrap(), file);

        let unverified = SquashFile { verification: None, record: RecordKind::None, ..example_file() };
        assert_eq!(SquashFile::parse(&unverified.to_toml()).unwrap(), unverified);
    }

    #[test]
    fn proposal_file_reports_every_problem() {
        let text =
            "record = \"all\"\n[[migration]]\nid = \"x\"\n[[migration]]\nid = \"y\"\nmerged_from = [1]\nkept = \"z\"\n";
        let problems = SquashFile::parse(text).unwrap_err().into_vec();
        assert_eq!(
            problems,
            vec![
                "the file: `base_release` must be a string",
                "the file: `record` must be \"hash\", \"hash+ids\" or \"none\"",
                "[[migration]] #1: needs exactly one of `merged_from` and `kept`",
                "[[migration]] #2: needs exactly one of `merged_from` and `kept`",
            ]
        );
    }

    #[test]
    fn release_names_cannot_escape_the_proposals_directory() {
        for name in ["../R4", "R4/x", "R4\\x", "", ".", ".."] {
            assert!(crate::proposal_file::check_release_name(name).is_err(), "{name:?}");
        }
        for name in ["R4p1", "2027-01_hotfix", "1.4.0", "2026.11"] {
            assert!(crate::proposal_file::check_release_name(name).is_ok(), "{name:?}");
        }
    }

    #[test]
    fn release_names_cannot_be_windows_device_names() {
        for name in ["NUL", "nul", "Con", "PRN", "aux", "COM1", "com9", "LPT3", "lpt0"] {
            assert!(crate::proposal_file::check_release_name(name).is_err(), "{name:?}");
        }
        for name in ["NULL", "CONSOLE", "COM", "COM10", "LPT", "R1", "AUX2"] {
            assert!(crate::proposal_file::check_release_name(name).is_ok(), "{name:?}");
        }
    }
}
