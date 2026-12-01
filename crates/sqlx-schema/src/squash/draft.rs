//! Squash drafts: merge development migrations into fewer.
//!
//! Consecutive development migrations merge into one migration. SQL-only
//! single-transaction migrations concatenate, keeping only the commits
//! PostgreSQL needs (numbered files, statements outside a transaction,
//! after a file adding an enum label); the other originals share a
//! transaction. Migrations with code (in a code file,
//! `src/migrations/m<id>.rs`) merge too: the merged migration's code runs
//! the originals' code with the SQL between them as [`Steps`](crate::Steps),
//! phased when any original is (then resumable, as each original must be,
//! but not abortable), and its generated code file declares the originals'
//! code files as submodules. Migrations stay separate when they have abort
//! files, run in phases without being resumable, have code but no code file,
//! declare tables receiving new `xmin` without having code, would mix a
//! single-transaction migration with code into a phased merge, or take part
//! in a `satisfies` link (another release line depends on them by id).
//!
//! The draft becomes a [`SquashProposal`](super::SquashProposal) for review,
//! and [`Verifier::verify_squash`](crate::verify::Verifier::verify_squash)
//! proves it gives the same schema and data as the migrations it replaces.

use sqlx_schema_layout::{LoadedDirectionFiles, LoadedMigration, LoadedSqlFile};

use crate::catalog::MigrationCatalog;
use crate::error::Error;
use crate::migration::{Direction, ExecutionMode, Migration, MigrationDefinition, MigrationId, SqlFile};
use crate::release::ReleaseName;
use crate::steps::{Step, Steps};

/// One step of a merged migration's code.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DraftStep {
    /// SQL between two code steps.
    Sql(String),
    /// The code of an original migration.
    Code(MigrationId),
}

/// The code of a merged migration: the originals' code and the SQL between
/// it, by direction.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct MergedCode {
    /// The up steps, run between `up.pre.sql` and `up.post.sql`.
    pub up_steps: Vec<DraftStep>,
    /// The down steps, run between `down.pre.sql` and `down.post.sql`.
    pub down_steps: Vec<DraftStep>,
    /// How the up direction runs.
    pub up: ExecutionMode,
    /// How the down direction runs.
    pub down: ExecutionMode,
    /// Every table an original declared as receiving new `xmin`.
    pub tables_receiving_new_xmin: Vec<&'static str>,
    /// The originals whose code it runs, in order.
    pub code_of: Vec<MigrationId>,
}

/// One migration of the squashed development migrations.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum DraftMigration {
    /// Several development migrations merged into one new migration.
    Merged {
        /// The new migration id: the prefix of the first migration it
        /// replaces, then `_squashed` (e.g. `0010_squashed`), so it runs in
        /// the same place.
        id: String,
        /// The development migrations it replaces, in the order they ran.
        source_migrations: Vec<MigrationId>,
        /// The pre files: the SQL before the first code step (all of it
        /// without code), each source file headed by a `-- from
        /// <migration>/<file>` comment, in one file per part that commits on
        /// its own (`up.pre.sql`, `up.pre.2.sql`, ...).
        up_pre: Vec<String>,
        /// The post files: the SQL after the last code step.
        up_post: Vec<String>,
        /// The down pre files, in reverse migration order, or `None` when
        /// any source migration is not reversible.
        down_pre: Option<Vec<String>>,
        /// The down post files.
        down_post: Vec<String>,
        /// The code, when a source has some.
        code: Option<Box<MergedCode>>,
        /// The sources' declared dependencies on other migrations (recorded
        /// in the proposal, and in the settings file when accepted).
        depends_on: Vec<sqlx_schema_layout::DeclaredDependency>,
    },
    /// A development migration that stays as it is.
    Kept {
        /// The development migration, which keeps its id and directory.
        migration: MigrationId,
        /// Why it was not merged, for the operator.
        reason: String,
    },
}

impl DraftMigration {
    /// The id the migration has after the squash.
    pub fn id(&self) -> &str {
        match self {
            DraftMigration::Merged { id, .. } => id,
            DraftMigration::Kept { migration, .. } => migration.as_str(),
        }
    }
}

/// The proposed migrations replacing the development migrations.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SquashDraft {
    /// The release the squashed migrations build on (the main head); `None`
    /// before the first release (an empty database).
    pub base_release: Option<ReleaseName>,
    /// The development migrations being replaced, in order.
    pub replaced_migrations: Vec<MigrationId>,
    /// The development migrations after the squash, in the order they run.
    pub migrations: Vec<DraftMigration>,
}

/// Whether a phased direction resumes (merged phased code must).
fn resumes(mode: ExecutionMode) -> bool {
    matches!(mode, ExecutionMode::SingleTransaction | ExecutionMode::Phased { resumable: true, .. })
}

/// Whether `migration` would merge `pending`'s single-transaction code into
/// a phased direction, or its own into one: in either direction, one has
/// code running in a single transaction and the other runs phased.
fn clash(pending: &[&Migration], migration: &Migration) -> bool {
    [Direction::Up, Direction::Down].into_iter().any(|direction| {
        let single_with_code = |migration: &Migration| {
            migration.has_code() && migration.mode(direction) == ExecutionMode::SingleTransaction
        };
        let phased = |migration: &Migration| migration.mode(direction) != ExecutionMode::SingleTransaction;
        (single_with_code(migration) && pending.iter().any(|other| phased(other)))
            || (phased(migration) && pending.iter().any(|other| single_with_code(other)))
    })
}

/// Whether merging `migration` into `pending` would put a commit between
/// two code steps of a direction whose merged code runs in one
/// transaction, where the steps cannot commit, or a statement that runs
/// outside a transaction between code steps, which run their SQL in one.
/// In one transaction the last pre file, the steps and the first post file
/// run together, so an enum label added there (by SQL or by code) before
/// more of it is lost too.
fn loses_commits(pending: &[&Migration], migration: &Migration) -> bool {
    let mut group: Vec<&Migration> = pending.to_vec();
    group.push(migration);
    [Direction::Up, Direction::Down].into_iter().any(|direction| {
        let single = group.iter().all(|migration| migration.mode(direction) == ExecutionMode::SingleTransaction);
        let (pre, steps, post) = SquashDraft::split(SquashDraft::segments(&group, direction));
        let outside = steps.iter().any(|step| {
            matches!(step, DraftStep::Sql(sql) if !matches!(crate::sql_text::outside_transaction(sql), Ok(None)))
        });
        if outside {
            return true;
        }
        if !single || steps.is_empty() {
            return false;
        }
        if steps.windows(2).any(|pair| matches!(pair, [DraftStep::Sql(_), DraftStep::Sql(_)])) {
            return true;
        }
        // The code's transaction, in order: whether each part may add a label.
        let transaction: Vec<bool> = pre
            .last()
            .map(|sql| crate::sql_text::adds_enum_label(sql))
            .into_iter()
            .chain(steps.iter().map(|step| {
                match step {
                    DraftStep::Sql(sql) => crate::sql_text::adds_enum_label(sql),
                    DraftStep::Code(id) => group
                        .iter()
                        .filter(|migration| migration.id == *id)
                        .any(|migration| code_adds_enum_label(migration)),
                }
            }))
            .chain(post.first().map(|sql| crate::sql_text::adds_enum_label(sql)))
            .collect();
        transaction.split_last().is_some_and(|(_, before_last)| before_last.iter().any(|adds| *adds))
    })
}

/// Whether `migration`'s code may add a label to an enum, which what runs
/// after it in its transaction cannot use: by the same scan of its code
/// file's text as for SQL, and always when that text is not known.
fn code_adds_enum_label(migration: &Migration) -> bool {
    migration.definition.code_source.is_none_or(crate::sql_text::adds_enum_label)
}

impl SquashDraft {
    /// Why a migration cannot be merged, or `None` when it can.
    pub(crate) fn reason_to_keep(catalog: &MigrationCatalog, migration: &Migration) -> Option<String> {
        if migration.has_code() && migration.definition.code_source.is_none() {
            return Some("has Rust code that is not in a code file (src/migrations/m<id>.rs)".to_owned());
        }
        if !resumes(migration.mode(Direction::Up)) || !resumes(migration.mode(Direction::Down)) {
            return Some("runs in phases without resuming".to_owned());
        }
        if migration.files.up.abort.is_some() || migration.files.down.abort.is_some() {
            return Some("has abort files".to_owned());
        }
        if !migration.definition.tables_receiving_new_xmin.is_empty() && !migration.has_code() {
            return Some("declares tables receiving new xmin without code".to_owned());
        }
        if catalog.is_linked_by_satisfies(migration.id) {
            return Some("is linked by satisfies to another release line".to_owned());
        }
        None
    }

    /// Plan a draft for the development migrations. A merged migration's id
    /// is the prefix of the first migration it replaces, then `_squashed`.
    pub fn plan(catalog: &MigrationCatalog) -> SquashDraft {
        let tree = catalog.tree();
        let development = tree.release(tree.development());
        let mut migrations = Vec::new();
        let mut pending_merge: Vec<&Migration> = Vec::new();

        let flush = |pending: &mut Vec<&Migration>, migrations: &mut Vec<DraftMigration>| {
            match pending.len() {
                0 => {}
                1 => migrations.push(DraftMigration::Kept {
                    migration: pending[0].id,
                    reason: "nothing to merge it with".to_owned(),
                }),
                _ => migrations.push(Self::merge(merged_id(pending), pending)),
            }
            pending.clear();
        };
        // A direction whose code runs in one transaction must keep doing so,
        // so it never shares a merge with a migration phased in that direction.
        // Code in one transaction cannot commit between SQL files, so a merge
        // that would put a commit between two code steps there is not made.
        let clashes = |pending: &[&Migration], migration: &Migration| {
            clash(pending, migration) || loses_commits(pending, migration)
        };

        for migration_id in &development.migrations {
            let migration = catalog.migration(*migration_id);
            match Self::reason_to_keep(catalog, migration) {
                None => {
                    if clashes(&pending_merge, migration) {
                        flush(&mut pending_merge, &mut migrations);
                    }
                    pending_merge.push(migration);
                }
                Some(reason) => {
                    flush(&mut pending_merge, &mut migrations);
                    migrations.push(DraftMigration::Kept { migration: migration.id, reason });
                }
            }
        }
        flush(&mut pending_merge, &mut migrations);

        SquashDraft {
            base_release: development.parent,
            replaced_migrations: development.migrations.clone(),
            migrations,
        }
    }

    /// The SQL files of `migrations` in `direction` without their code, as
    /// [`segments`](Self::segments) joins them: one text per file that
    /// commits on its own, each original headed by a `-- from
    /// <migration>/<file>` comment. The SQL steps of a squash's merged code
    /// (which exist only in its code file) are files of their own in its
    /// code's place, in order. For a release retirement's baseline; refused
    /// when merged code cannot be read.
    pub(crate) fn sql_files(migrations: &[&Migration], direction: Direction) -> Result<Vec<String>, Error> {
        let mut files = Vec::new();
        for segment in Self::segments(migrations, direction) {
            match segment {
                DraftStep::Sql(sql) => files.push(sql),
                DraftStep::Code(id) => {
                    let code = migrations
                        .iter()
                        .find(|migration| migration.id == id)
                        .and_then(|migration| migration.definition.code);
                    let steps = crate::steps::merged_sql(code, direction)
                        .map_err(|problem| Error::refused(format!("the code of {id} cannot be retired: {problem}")))?;
                    files.extend(steps.into_iter().map(str::to_owned));
                }
            }
        }
        Ok(files)
    }

    /// `migrations` in `direction` as SQL and code segments: each one's pre
    /// files, its code, its post files. Adjacent SQL is joined, except
    /// where the original commits between: between its numbered files of a
    /// phase, between the pre and post files of a phased migration without
    /// code, around a statement that runs outside a transaction, and after
    /// a file that adds an enum label (what follows may use it). Joined
    /// files are separated by the session reset the runner runs before
    /// each file, so a `SET ROLE` or `SET search_path` holds for its own
    /// file only, as it did.
    fn segments(migrations: &[&Migration], direction: Direction) -> Vec<DraftStep> {
        let mut segments: Vec<DraftStep> = Vec::new();
        // Whether the next SQL file commits apart from the SQL before it.
        let mut commit_before = false;
        let push_sql =
            |segments: &mut Vec<DraftStep>, commit_before: bool, migration: MigrationId, file: &SqlFile| match segments
                .last_mut()
            {
                Some(DraftStep::Sql(text)) if !commit_before => {
                    // The runner gives each original file the session's own
                    // role and search_path; a `SET` in the one before must not
                    // reach this one.
                    text.push_str(&format!(
                        "-- the session as each original file starts\n{}\n\n",
                        crate::executor::RESET_SESSION
                    ));
                    append_file(text, migration, file.file_name, file.sql);
                }
                _ => {
                    let mut text = String::new();
                    append_file(&mut text, migration, file.file_name, file.sql);
                    segments.push(DraftStep::Sql(text));
                }
            };
        // A statement run outside a transaction stays alone in its file.
        let outside = |file: &SqlFile| !matches!(crate::sql_text::outside_transaction(file.sql), Ok(None));
        // A label added to an enum cannot be used before a commit, and the
        // SQL after the file (another migration's too) may use it.
        let commits_after = |file: &SqlFile| outside(file) || crate::sql_text::adds_enum_label(file.sql);
        for migration in migrations {
            let files = migration.direction_files(direction);
            for (index, file) in files.pre.iter().enumerate() {
                push_sql(&mut segments, commit_before || index > 0 || outside(file), migration.id, file);
                commit_before = commits_after(file);
            }
            if migration.has_code() {
                segments.push(DraftStep::Code(migration.id));
            } else if migration.mode(direction) != ExecutionMode::SingleTransaction {
                commit_before = true;
            }
            for (index, file) in files.post.iter().enumerate() {
                push_sql(&mut segments, commit_before || index > 0 || outside(file), migration.id, file);
                commit_before = commits_after(file);
            }
        }
        segments
    }

    /// `segments` split into the SQL before the first code step (all of it
    /// without code), the steps from the first code step to the last, and
    /// the SQL after the last: one file per SQL segment.
    fn split(segments: Vec<DraftStep>) -> (Vec<String>, Vec<DraftStep>, Vec<String>) {
        let is_code = |step: &DraftStep| matches!(step, DraftStep::Code(_));
        let sql = |steps: &[DraftStep]| -> Vec<String> {
            steps
                .iter()
                .filter_map(|step| match step {
                    DraftStep::Sql(sql) => Some(sql.clone()),
                    DraftStep::Code(_) => None,
                })
                .collect()
        };
        let (Some(first), Some(last)) = (segments.iter().position(is_code), segments.iter().rposition(is_code)) else {
            return (sql(&segments), Vec::new(), Vec::new());
        };
        let pre = sql(segments.get(..first).unwrap_or_default());
        let post = sql(segments.get(last + 1..).unwrap_or_default());
        let steps = segments.get(first..=last).unwrap_or_default().to_vec();
        (pre, steps, post)
    }

    fn merge(id: String, migrations: &[&Migration]) -> DraftMigration {
        let (up_pre, up_steps, up_post) = Self::split(Self::segments(migrations, Direction::Up));
        let reversible = migrations.iter().all(|migration| migration.is_reversible());
        let reversed: Vec<&Migration> = migrations.iter().rev().copied().collect();
        let (down_pre, down_steps, down_post) = if reversible {
            let (pre, steps, post) = Self::split(Self::segments(&reversed, Direction::Down));
            (Some(pre), steps, post)
        } else {
            (None, Vec::new(), Vec::new())
        };
        let code_of: Vec<MigrationId> =
            migrations.iter().filter(|migration| migration.has_code()).map(|migration| migration.id).collect();
        let merged_mode = |direction: Direction| {
            if migrations.iter().any(|migration| migration.mode(direction) != ExecutionMode::SingleTransaction) {
                ExecutionMode::Phased { resumable: true, abortable: false }
            } else {
                ExecutionMode::SingleTransaction
            }
        };
        let code = (!code_of.is_empty()).then(|| {
            Box::new({
                let mut tables: Vec<&'static str> = Vec::new();
                for table in migrations.iter().flat_map(|migration| migration.definition.tables_receiving_new_xmin) {
                    if !tables.contains(table) {
                        tables.push(table);
                    }
                }
                MergedCode {
                    up_steps,
                    down_steps,
                    up: merged_mode(Direction::Up),
                    down: merged_mode(Direction::Down),
                    tables_receiving_new_xmin: tables,
                    code_of,
                }
            })
        });
        // The sources' declared dependencies, except on each other.
        let mut depends_on: Vec<sqlx_schema_layout::DeclaredDependency> = Vec::new();
        for dependency in migrations.iter().flat_map(|migration| migration.files.depends_on) {
            let on_a_source = migrations.iter().any(|migration| migration.id.as_str() == dependency.migration);
            if !on_a_source && !depends_on.iter().any(|known| known.migration == dependency.migration) {
                depends_on.push(sqlx_schema_layout::DeclaredDependency {
                    migration: dependency.migration.to_owned(),
                    reason: dependency.reason.to_owned(),
                });
            }
        }
        DraftMigration::Merged {
            id,
            source_migrations: migrations.iter().map(|migration| migration.id).collect(),
            up_pre,
            up_post,
            down_pre,
            down_post,
            code,
            depends_on,
        }
    }
}

/// Append one SQL file to `sql`, headed by where it comes from.
fn append_file(sql: &mut String, migration: MigrationId, file_name: &str, file_sql: &str) {
    // A file may end its last statement without `;`; joined with the next
    // file it would fuse with that file's first statement.
    let normalized = sqlx_schema_layout::normalized_sql(file_sql);
    let body = normalized.trim_end();
    let terminator = if body.ends_with(';') || body.is_empty() { "" } else { "\n;" };
    sql.push_str(&format!("-- from {migration}/{file_name}\n{body}{terminator}\n\n"));
}

/// The id of a migration merged from `migrations`: the prefix of the first
/// (the digits before the first `_`) and `_squashed`, or the first's id and
/// `_squashed` when it has no such prefix.
///
/// When the first is itself a squash's result (`<prefix>_squashed...`), that
/// id is taken, and was run by databases in its old version, so the new one
/// gets the first 8 hex digits of the fingerprint of what it replaces:
/// `0010_squashed_1f2e3d4c`.
fn merged_id(migrations: &[&Migration]) -> String {
    let Some(first) = migrations.first().map(|migration| migration.id.as_str()) else {
        return "squashed".to_owned();
    };
    let plain = match first.split_once('_') {
        Some((prefix, _)) if !prefix.is_empty() && prefix.bytes().all(|byte| byte.is_ascii_digit()) => {
            format!("{prefix}_squashed")
        }
        _ => format!("{first}_squashed"),
    };
    if first != plain && !first.starts_with(&format!("{plain}_")) {
        return plain;
    }
    let pairs: Vec<(&str, String)> =
        migrations.iter().map(|migration| (migration.id.as_str(), migration.checksum.to_hex())).collect();
    let fingerprint = crate::migration::fingerprint(pairs.iter().map(|(id, checksum)| (*id, checksum.as_str())));
    format!("{plain}_{}", fingerprint.get(..8).unwrap_or(&fingerprint))
}

/// `files` as the numbered files of `phase` (`pre` or `post`) of direction
/// `prefix` (`up` or `down`): `up.pre.sql`, `up.pre.2.sql`, ...
pub(crate) fn numbered_files(prefix: &str, phase: &str, files: &[String]) -> Vec<LoadedSqlFile> {
    files
        .iter()
        .enumerate()
        .map(|(index, sql)| LoadedSqlFile {
            file_name: if index == 0 {
                format!("{prefix}.{phase}.sql")
            } else {
                format!("{prefix}.{phase}.{}.sql", index + 1)
            },
            sql: sql.clone(),
        })
        .collect()
}

impl DraftMigration {
    /// The merged migration's files as they are written to the proposal:
    /// `up.pre.sql` (and `up.post.sql` around code, and numbered files
    /// `up.pre.2.sql`, ... where the originals commit between) and, when
    /// reversible, the same for down. `None` for a kept migration, whose
    /// files stay where they are.
    pub fn merged_files(&self) -> Option<LoadedMigration> {
        let DraftMigration::Merged { id, up_pre, up_post, down_pre, down_post, depends_on, .. } = self else {
            return None;
        };
        let direction = |prefix: &str, pre: &[String], post: &[String]| LoadedDirectionFiles {
            pre: numbered_files(prefix, "pre", pre),
            post: numbered_files(prefix, "post", post),
            abort: None,
        };
        Some(LoadedMigration {
            migration_id: id.clone(),
            up: direction("up", up_pre, up_post),
            down: down_pre.as_deref().map(|pre| direction("down", pre, down_post)).unwrap_or_default(),
            depends_on: depends_on.clone(),
            copy_of: None,
        })
    }

    /// The code of a merged migration, when it has some.
    pub fn merged_code(&self) -> Option<&MergedCode> {
        match self {
            DraftMigration::Merged { code, .. } => code.as_deref(),
            DraftMigration::Kept { .. } => None,
        }
    }
}

impl MergedCode {
    /// The definition the merged migration `id` runs with, its code being
    /// the originals' code (from `catalog`) and the SQL between it. The
    /// steps are registered for `id`, so runnable before the generated code
    /// file is compiled (for verification).
    pub(crate) fn runtime_definition(&self, catalog: &MigrationCatalog, id: &'static str) -> MigrationDefinition {
        let steps = |steps: &[DraftStep]| -> &'static [Step] {
            let list: Vec<Step> = steps
                .iter()
                .map(|step| match step {
                    DraftStep::Sql(sql) => Step::Sql(crate::leak::text(sql)),
                    DraftStep::Code(original) => Step::Code(catalog.migration(*original).definition.code),
                })
                .collect();
            Box::leak(list.into_boxed_slice())
        };
        crate::steps::register(MigrationId::new(id), Steps::new(steps(&self.up_steps), steps(&self.down_steps)));
        MigrationDefinition {
            id,
            up: self.up,
            down: self.down,
            code: Some(crate::steps::registered_steps),
            tables_receiving_new_xmin: crate::leak::texts(
                &self.tables_receiving_new_xmin.iter().map(|table| (*table).to_owned()).collect::<Vec<_>>(),
            ),
            code_source: None,
        }
    }

    /// The generated code file `src/migrations/m<id>/mod.rs` of merged
    /// migration `id` from `sources`: the originals' code files become its
    /// submodules, unchanged.
    pub fn code_file(&self, id: &str, sources: &[MigrationId]) -> String {
        let sources: Vec<&str> = sources.iter().map(|source| source.as_str()).collect();
        let mut text = format!(
            "//! `{id}`: merged by `squash` from {}. Its code runs the steps below\n\
             //! between its pre and post SQL files: the originals' code (their code\n\
             //! files, unchanged, are the submodules) and the SQL between them.\n\n",
            sources.join(", ")
        );
        for original in &self.code_of {
            text.push_str(&format!("pub mod m{original};\n"));
        }
        text.push_str("\nuse sqlx_schema::{Execution, ExecutionMode, Step, Steps};\n\n");
        let steps_rust = |steps: &[DraftStep]| -> String {
            let items: Vec<String> = steps
                .iter()
                .map(|step| match step {
                    DraftStep::Code(original) => format!("    Step::Code(m{original}::EXECUTION.code),\n"),
                    // A raw string keeps the SQL readable; a carriage return
                    // is not allowed in one, so such SQL is an escaped string.
                    DraftStep::Sql(sql) if sql.contains('\r') => format!("    Step::Sql({sql:?}),\n"),
                    DraftStep::Sql(sql) => {
                        let hashes = "#".repeat(
                            (1..).find(|count| !sql.contains(&format!("\"{}", "#".repeat(*count)))).unwrap_or(1),
                        );
                        format!("    Step::Sql(r{hashes}\"{sql}\"{hashes}),\n")
                    }
                })
                .collect();
            format!("&[\n{}]", items.concat())
        };
        let mode_rust = |mode: ExecutionMode| match mode {
            ExecutionMode::SingleTransaction => "ExecutionMode::SingleTransaction".to_owned(),
            ExecutionMode::Phased { resumable, abortable } => {
                format!("ExecutionMode::Phased {{ resumable: {resumable}, abortable: {abortable} }}")
            }
        };
        let tables: Vec<String> = self.tables_receiving_new_xmin.iter().map(|table| format!("{table:?}")).collect();
        text.push_str(&format!(
            "/// The up steps, between up.pre.sql and up.post.sql.\n\
             const UP: &[Step] = {};\n\n\
             /// The down steps, between down.pre.sql and down.post.sql.\n\
             const DOWN: &[Step] = {};\n\n\
             /// How `{id}` runs.\n\
             pub const EXECUTION: Execution = Execution {{\n    \
             up: {},\n    down: {},\n    \
             code: Some(|| Box::new(Steps::new(UP, DOWN))),\n    \
             tables_receiving_new_xmin: &[{}],\n}};\n",
            steps_rust(&self.up_steps),
            steps_rust(&self.down_steps),
            mode_rust(self.up),
            mode_rust(self.down),
            tables.join(", ")
        ));
        text
    }
}

impl SquashDraft {
    /// The draft as runnable migrations, for verification.
    pub fn executable(&self, catalog: &MigrationCatalog) -> ExecutableSquash {
        let release = catalog.tree().development();
        let migrations = self
            .migrations
            .iter()
            .filter_map(|draft_migration| match draft_migration {
                DraftMigration::Kept { migration, .. } => Some(*catalog.migration(*migration)),
                DraftMigration::Merged { code, .. } => draft_migration
                    .merged_files()
                    .map(|loaded| merged_migration(catalog, &loaded, code.as_deref(), release)),
            })
            .collect();
        ExecutableSquash {
            base_release: self.base_release,
            replaced_migrations: self.replaced_migrations.clone(),
            migrations,
        }
    }
}

/// A merged migration from its files and, when it has code, the code's
/// runtime definition.
pub(crate) fn merged_migration(
    catalog: &MigrationCatalog,
    loaded: &LoadedMigration,
    code: Option<&MergedCode>,
    release: ReleaseName,
) -> Migration {
    let migration = crate::leak::loaded_migration(loaded, release);
    match code {
        None => migration,
        Some(code) => Migration::new(migration.files, code.runtime_definition(catalog, migration.id.as_str()), release),
    }
}

/// A squash in runnable form: the migrations development would have, and
/// the development migrations they replace. Built from a fresh
/// [`SquashDraft`] or from a proposal on disk (possibly edited), and
/// checked by [`Verifier::verify_squash`](crate::verify::Verifier::verify_squash).
#[derive(Clone, Debug)]
pub struct ExecutableSquash {
    /// The release both build on (the main head); `None` for an empty
    /// database (before the first release, or a baseline replacing a whole
    /// history).
    pub base_release: Option<ReleaseName>,
    /// The development migrations being replaced, in order.
    pub replaced_migrations: Vec<MigrationId>,
    /// The migrations in run order: merged ones built from their files (and
    /// the originals' code), kept ones as in the catalog.
    pub migrations: Vec<Migration>,
}

impl std::fmt::Display for SquashDraft {
    /// One line per migration: merged (from which, with whose code) or kept (why).
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, migration) in self.migrations.iter().enumerate() {
            if index > 0 {
                writeln!(formatter)?;
            }
            match migration {
                DraftMigration::Merged { id, source_migrations, down_pre, code, .. } => {
                    let sources: Vec<&str> = source_migrations.iter().map(|migration| migration.as_str()).collect();
                    let reversible =
                        if down_pre.is_some() { "" } else { " (not reversible: a source migration has no down files)" };
                    let code = code.as_ref().map_or_else(String::new, |code| {
                        let originals: Vec<&str> = code.code_of.iter().map(|migration| migration.as_str()).collect();
                        format!(" (runs the code of {})", originals.join(", "))
                    });
                    write!(formatter, "merged {id} from {}{code}{reversible}", sources.join(", "))?;
                }
                DraftMigration::Kept { migration, reason } => write!(formatter, "kept   {migration}: {reason}")?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{CatalogDefinition, EmbeddedMigrations};
    use crate::migration::{DirectionFiles, EmbeddedMigration, SqlFile};
    use crate::release::ReleaseDefinition;

    const fn migration(id: &'static str, up: &'static [SqlFile]) -> EmbeddedMigration {
        EmbeddedMigration {
            id,
            up: DirectionFiles { pre: up, post: &[], abort: None },
            down: DirectionFiles::EMPTY,
            depends_on: &[],
            copy_of: None,
        }
    }

    #[test]
    fn merged_files_without_a_final_semicolon_do_not_fuse() {
        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration("0001_base", &[SqlFile { file_name: "up.pre.sql", sql: "SELECT 0;" }]),
            migration("0002_a", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE a (x int)\n" }]),
            migration("0003_b", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE b (x int);" }]),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["0001_base"]),
            ReleaseDefinition::development("R1", &["0002_a", "0003_b"]),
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
        let draft = SquashDraft::plan(&catalog);
        let [DraftMigration::Merged { id, up_pre, .. }] = &draft.migrations[..] else {
            panic!("expected one merged migration: {:?}", draft.migrations);
        };
        assert_eq!(id, "0002_squashed", "the merged migration runs where the first one did");
        let [up_sql] = &up_pre[..] else { panic!("one pre file: {up_pre:?}") };
        assert!(up_sql.contains("CREATE TABLE a (x int)\n;\n"), "{up_sql}");
        assert!(up_sql.contains("CREATE TABLE b (x int);\n") && !up_sql.contains("(x int);\n;"), "{up_sql}");
    }

    #[test]
    fn a_session_set_in_one_original_does_not_reach_the_next_in_the_same_file() {
        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration("0001_base", &[SqlFile { file_name: "up.pre.sql", sql: "SELECT 0;" }]),
            migration(
                "0002_a",
                &[SqlFile { file_name: "up.pre.sql", sql: "SET ROLE app_owner; CREATE TABLE a (x int);" }],
            ),
            migration("0003_b", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE b (x int);" }]),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["0001_base"]),
            ReleaseDefinition::development("R1", &["0002_a", "0003_b"]),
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
        let draft = SquashDraft::plan(&catalog);
        let [DraftMigration::Merged { up_pre, .. }] = &draft.migrations[..] else {
            panic!("expected one merged migration: {:?}", draft.migrations);
        };
        let [up_sql] = &up_pre[..] else { panic!("one pre file: {up_pre:?}") };
        // As the runner resets the session before each original file.
        let reset = up_sql.find(crate::executor::RESET_SESSION).expect(up_sql);
        assert!(up_sql.find("SET ROLE").unwrap() < reset && reset < up_sql.find("CREATE TABLE b").unwrap(), "{up_sql}");
        assert_eq!(up_sql.matches(crate::executor::RESET_SESSION).count(), 1, "{up_sql}");
    }

    #[test]
    fn generated_code_keeps_any_sql_a_literal() {
        let code = MergedCode {
            up_steps: vec![
                DraftStep::Sql("SELECT '\"#';".to_owned()),
                DraftStep::Sql("SELECT 1;\rSELECT 2;".to_owned()),
            ],
            down_steps: Vec::new(),
            up: ExecutionMode::SingleTransaction,
            down: ExecutionMode::SingleTransaction,
            tables_receiving_new_xmin: Vec::new(),
            code_of: Vec::new(),
        };
        let text = code.code_file("0001_squashed", &[]);
        assert!(text.contains("    Step::Sql(r##\"SELECT '\"#';\"##),\n"), "{text}");
        assert!(text.contains("    Step::Sql(\"SELECT 1;\\rSELECT 2;\"),\n"), "{text}");
    }

    #[test]
    fn single_transaction_code_never_runs_in_a_phased_direction() {
        let code = |id: &'static str, up: ExecutionMode, down: ExecutionMode| {
            let embedded: &'static EmbeddedMigration =
                Box::leak(Box::new(migration(id, &[SqlFile { file_name: "up.pre.sql", sql: "SELECT 1;" }])));
            let definition = MigrationDefinition {
                up,
                down,
                code: Some(|| Box::new(crate::steps::Steps::new(&[], &[]))),
                code_source: Some("// code"),
                ..MigrationDefinition::defaults(id)
            };
            Migration::new(embedded, definition, ReleaseName::new("development"))
        };
        let phased = ExecutionMode::Phased { resumable: true, abortable: false };
        let single = ExecutionMode::SingleTransaction;
        // Up phased, down in one transaction with code; and a migration phased both ways.
        let first = code("0001_a", phased, single);
        let second = code("0002_b", phased, phased);
        assert!(clash(&[&first], &second), "the down direction would run first's code without a transaction");
        let third = code("0003_c", phased, single);
        assert!(!clash(&[&first], &third), "same modes in each direction");
    }

    #[test]
    fn code_in_one_transaction_is_not_merged_around_a_commit() {
        let with_code = |id: &'static str, pre: &'static [SqlFile]| {
            let embedded: &'static EmbeddedMigration = Box::leak(Box::new(migration(id, pre)));
            let definition = MigrationDefinition {
                code: Some(|| Box::new(crate::steps::Steps::new(&[], &[]))),
                code_source: Some("// code"),
                ..MigrationDefinition::defaults(id)
            };
            Migration::new(embedded, definition, ReleaseName::new("development"))
        };
        let numbered: &'static [SqlFile] = &[
            SqlFile { file_name: "up.pre.sql", sql: "SELECT 1;" },
            SqlFile { file_name: "up.pre.2.sql", sql: "SELECT 2;" },
        ];
        let first = with_code("0001_a", &[SqlFile { file_name: "up.pre.sql", sql: "SELECT 0;" }]);
        let second = with_code("0002_b", numbered);
        // The commit between 0002's files would fall between the two code steps.
        assert!(loses_commits(&[&first], &second));
        // Alone, its files are the merged migration's numbered pre files.
        assert!(!loses_commits(&[], &second));
        // A label added in the last pre file or between code steps would
        // share the code's transaction with what follows it.
        let label: &'static [SqlFile] = &[SqlFile { file_name: "up.pre.sql", sql: "ALTER TYPE mood ADD VALUE 'ok';" }];
        let adds_label = Migration::new(
            Box::leak(Box::new(migration("0003_label", label))),
            MigrationDefinition::defaults("0003_label"),
            ReleaseName::new("development"),
        );
        let after = with_code("0004_c", &[]);
        assert!(loses_commits(&[&adds_label], &after));
        assert!(loses_commits(&[&first, &adds_label], &after));
        // Code first, then the label: the label is the last thing in the transaction.
        assert!(!loses_commits(&[&first], &adds_label));
    }

    #[test]
    fn code_adding_an_enum_label_is_not_merged_with_what_follows_in_its_transaction() {
        let with_code = |id: &'static str, code_source: Option<&'static str>| {
            let embedded: &'static EmbeddedMigration = Box::leak(Box::new(migration(id, &[])));
            let definition = MigrationDefinition {
                code: Some(|| Box::new(crate::steps::Steps::new(&[], &[]))),
                code_source,
                ..MigrationDefinition::defaults(id)
            };
            Migration::new(embedded, definition, ReleaseName::new("development"))
        };
        let uses: &'static [SqlFile] =
            &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE t (m mood DEFAULT 'ok');" }];
        let uses_label = Migration::new(
            Box::leak(Box::new(migration("0002_use", uses))),
            MigrationDefinition::defaults("0002_use"),
            ReleaseName::new("development"),
        );
        let adds_label = with_code("0001_label", Some("query(\"ALTER TYPE mood ADD VALUE 'ok'\")"));
        // The SQL after the code would be the first post file, in its transaction.
        assert!(loses_commits(&[&adds_label], &uses_label));
        // So would the next code.
        assert!(loses_commits(&[&adds_label], &with_code("0003_code", Some("// code"))));
        // Code whose text is not known could add one too.
        let unknown = with_code("0004_unknown", None);
        assert!(loses_commits(&[&unknown], &uses_label));
        // Code that adds none merges.
        assert!(!loses_commits(&[&with_code("0005_plain", Some("// code"))], &uses_label));
    }

    #[test]
    fn a_migration_adding_an_enum_label_commits_before_the_next() {
        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration("0001_base", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TYPE mood AS ENUM ('sad');" }]),
            migration("0002_label", &[SqlFile { file_name: "up.pre.sql", sql: "ALTER TYPE mood ADD VALUE 'ok';" }]),
            migration("0003_use", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE t (m mood DEFAULT 'ok');" }]),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["0001_base"]),
            ReleaseDefinition::development("R1", &["0002_label", "0003_use"]),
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
        let draft = SquashDraft::plan(&catalog);
        let [merged @ DraftMigration::Merged { .. }] = &draft.migrations[..] else {
            panic!("expected one merged migration: {:?}", draft.migrations);
        };
        let files = merged.merged_files().unwrap();
        let sql: Vec<&str> = files.up.pre.iter().map(|file| file.sql.as_str()).collect();
        assert_eq!(sql.len(), 2, "{sql:?}");
        assert!(sql[0].contains("ADD VALUE 'ok'") && sql[1].contains("DEFAULT 'ok'"), "{sql:?}");
    }

    #[test]
    fn merged_sql_keeps_the_commits_of_numbered_files_and_phases() {
        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration("0001_base", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TYPE mood AS ENUM ('sad');" }]),
            EmbeddedMigration {
                id: "0002_label",
                up: DirectionFiles {
                    pre: &[
                        SqlFile { file_name: "up.pre.sql", sql: "ALTER TYPE mood ADD VALUE 'ok';" },
                        SqlFile { file_name: "up.pre.2.sql", sql: "CREATE TABLE t (m mood DEFAULT 'ok');" },
                    ],
                    post: &[],
                    abort: None,
                },
                down: DirectionFiles::EMPTY,
                depends_on: &[],
                copy_of: None,
            },
            EmbeddedMigration {
                id: "0003_phased",
                up: DirectionFiles {
                    pre: &[SqlFile { file_name: "up.pre.sql", sql: "ALTER TYPE mood ADD VALUE 'glad';" }],
                    post: &[SqlFile { file_name: "up.post.sql", sql: "CREATE TABLE u (m mood DEFAULT 'glad');" }],
                    abort: None,
                },
                down: DirectionFiles::EMPTY,
                depends_on: &[],
                copy_of: None,
            },
            migration("0004_other", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE v (x int);" }]),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["0001_base"]),
            ReleaseDefinition::development("R1", &["0002_label", "0003_phased", "0004_other"]),
        ];
        static DEFINITIONS: &[MigrationDefinition] = &[MigrationDefinition {
            up: ExecutionMode::Phased { resumable: true, abortable: false },
            code_source: Some("// phased"),
            ..MigrationDefinition::defaults("0003_phased")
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
        let draft = SquashDraft::plan(&catalog);
        let [merged @ DraftMigration::Merged { code: None, .. }] = &draft.migrations[..] else {
            panic!("expected one merged migration without code: {:?}", draft.migrations);
        };
        // Each label commits before the SQL using it: 0002's two files, and
        // 0003's pre and post files, which run in phases.
        let files = merged.merged_files().unwrap();
        let names: Vec<&str> = files.up.pre.iter().map(|file| file.file_name.as_str()).collect();
        assert_eq!(names, ["up.pre.sql", "up.pre.2.sql", "up.pre.3.sql"]);
        let sql: Vec<&str> = files.up.pre.iter().map(|file| file.sql.as_str()).collect();
        assert!(sql[0].contains("ADD VALUE 'ok'") && !sql[0].contains("DEFAULT 'ok'"), "{sql:?}");
        assert!(sql[1].contains("DEFAULT 'ok'") && sql[1].contains("ADD VALUE 'glad'"), "{sql:?}");
        assert!(!sql[1].contains("DEFAULT 'glad'") && sql[2].contains("DEFAULT 'glad'"), "{sql:?}");
        assert!(sql[2].contains("CREATE TABLE v"), "{sql:?}");
    }
}
