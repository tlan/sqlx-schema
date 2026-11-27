//! Squash drafts: merge the development migrations into release migrations at a
//! release cut.
//!
//! Consecutive migrations that are single-transaction SQL only merge into one
//! migration: their pre and post files run in the same transaction anyway, so
//! concatenating them keeps the meaning. Migrations stay separate when they have
//! code, run in phases, have abort files, declare tables receiving new
//! `xmin`, or take part in a `satisfies` link (another release line depends
//! on them by id).
//!
//! The draft becomes a [`SquashProposal`](super::SquashProposal) for review,
//! and [`Verifier::verify_squash`](crate::verify::Verifier::verify_squash)
//! proves it gives the same schema and data as the migrations it replaces.

use std::fmt::Write as _;

use sqlx_schema_layout::{LoadedDirectionFiles, LoadedMigration, LoadedSqlFile};

use crate::catalog::MigrationCatalog;
use crate::migration::{
    Direction, DirectionFiles, EmbeddedMigration, ExecutionMode, Migration, MigrationDefinition, MigrationId, SqlFile,
};
use crate::release::ReleaseName;

/// One migration of the squashed release.
#[derive(Clone, Debug)]
pub enum DraftMigration {
    /// Several development migrations merged into one new migration.
    Merged {
        /// The new migration id, `<prefix>_<position>_squashed`.
        id: String,
        /// The development migrations it replaces, in the order they ran.
        source_migrations: Vec<MigrationId>,
        /// Their up pre and post files concatenated, each headed by a
        /// `-- from <migration>/<file>` comment.
        up_sql: String,
        /// Their down files concatenated in reverse migration order, or
        /// `None` when any source migration is not reversible.
        down_sql: Option<String>,
        /// The sources' declared dependencies on other migrations (written to
        /// the merged migration's `migration.toml`).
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
    /// The id the migration has in the squashed release.
    pub fn id(&self) -> &str {
        match self {
            DraftMigration::Merged { id, .. } => id,
            DraftMigration::Kept { migration, .. } => migration.as_str(),
        }
    }
}

/// The proposed migrations replacing the development release.
#[derive(Clone, Debug)]
pub struct SquashDraft {
    /// The release the squashed migrations build on (the main head).
    pub base_release: ReleaseName,
    /// The development migrations being replaced, in order.
    pub replaced_migrations: Vec<MigrationId>,
    /// The migrations of the squashed release, in the order they run.
    pub migrations: Vec<DraftMigration>,
}

/// Plans squash drafts.
pub struct SquashPlanner;

impl SquashPlanner {
    /// Why a migration cannot be merged, or `None` when it can.
    pub(crate) fn reason_to_keep(catalog: &MigrationCatalog, migration: &Migration) -> Option<String> {
        if migration.has_code() {
            return Some("has Rust code".to_owned());
        }
        if migration.mode(Direction::Up) != ExecutionMode::SingleTransaction
            || migration.mode(Direction::Down) != ExecutionMode::SingleTransaction
        {
            return Some("runs in phases".to_owned());
        }
        if migration.files.up.abort.is_some() || migration.files.down.abort.is_some() {
            return Some("has abort files".to_owned());
        }
        if !migration.definition.tables_receiving_new_xmin.is_empty() {
            return Some("declares tables receiving new xmin".to_owned());
        }
        if catalog.is_linked_by_satisfies(migration.id) {
            return Some("is linked by satisfies to another release line".to_owned());
        }
        None
    }

    /// Plan a draft for the development release. Merged migrations get ids
    /// `<migration_prefix>_<number>_squashed`, e.g. `r4_0001_squashed`.
    pub fn plan(catalog: &MigrationCatalog, migration_prefix: &str) -> SquashDraft {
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
                _ => {
                    let id = format!("{migration_prefix}_{:04}_squashed", migrations.len() + 1);
                    migrations.push(Self::merge(id, pending));
                }
            }
            pending.clear();
        };

        for migration_id in &development.migrations {
            let migration = catalog.migration(*migration_id);
            match Self::reason_to_keep(catalog, migration) {
                None => pending_merge.push(migration),
                Some(reason) => {
                    flush(&mut pending_merge, &mut migrations);
                    migrations.push(DraftMigration::Kept { migration: migration.id, reason });
                }
            }
        }
        flush(&mut pending_merge, &mut migrations);

        SquashDraft { base_release: tree.main_head(), replaced_migrations: development.migrations.clone(), migrations }
    }

    fn concatenate(migrations: &[&Migration], direction: Direction) -> String {
        let mut sql = String::new();
        for migration in migrations {
            let files = migration.direction_files(direction);
            for file in files.pre.iter().chain(files.post.iter()) {
                // A file may end its last statement without `;`; joined with
                // the next file it would fuse with that file's first statement.
                let body = file.sql.trim_end();
                let terminator = if body.ends_with(';') { "" } else { "\n;" };
                writeln!(sql, "-- from {}/{}\n{body}{terminator}\n", migration.id, file.file_name)
                    .expect("writing to a String cannot fail");
            }
        }
        sql
    }

    fn merge(id: String, migrations: &[&Migration]) -> DraftMigration {
        let up_sql = Self::concatenate(migrations, Direction::Up);
        let down_sql = migrations.iter().all(|migration| migration.is_reversible()).then(|| {
            let reversed: Vec<&Migration> = migrations.iter().rev().copied().collect();
            Self::concatenate(&reversed, Direction::Down)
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
            up_sql,
            down_sql,
            depends_on,
        }
    }
}

impl DraftMigration {
    /// The merged migration's files as they are written to the proposal:
    /// one `up.pre.sql` and, when reversible, one `down.pre.sql`. `None`
    /// for a kept migration, whose files stay where they are.
    pub fn merged_files(&self) -> Option<LoadedMigration> {
        let DraftMigration::Merged { id, up_sql, down_sql, depends_on, .. } = self else {
            return None;
        };
        let single_pre_file = |file_name: &str, sql: &str| LoadedDirectionFiles {
            pre: vec![LoadedSqlFile { file_name: file_name.to_owned(), sql: sql.to_owned() }],
            ..LoadedDirectionFiles::default()
        };
        Some(LoadedMigration {
            migration_id: id.clone(),
            up: single_pre_file("up.pre.sql", up_sql),
            down: down_sql.as_deref().map(|sql| single_pre_file("down.pre.sql", sql)).unwrap_or_default(),
            depends_on: depends_on.clone(),
            copy_of: None,
        })
    }
}

impl SquashDraft {
    /// The draft as runnable migrations, for verification.
    pub fn executable(&self, catalog: &MigrationCatalog) -> ExecutableSquash {
        let release = catalog.tree().development();
        let migrations = self
            .migrations
            .iter()
            .map(|draft_migration| match (draft_migration, draft_migration.merged_files()) {
                (DraftMigration::Kept { migration, .. }, _) => *catalog.migration(*migration),
                (DraftMigration::Merged { .. }, files) => {
                    leak_loaded_migration(&files.expect("a merged migration has files"), release)
                }
            })
            .collect();
        ExecutableSquash {
            base_release: self.base_release,
            replaced_migrations: self.replaced_migrations.clone(),
            migrations,
        }
    }
}

/// A squash in runnable form: the migrations the new release would have,
/// and the development migrations they replace. Built from a fresh
/// [`SquashDraft`] or from a proposal on disk (possibly edited), and
/// checked by [`Verifier::verify_squash`](crate::verify::Verifier::verify_squash).
#[derive(Clone, Debug)]
pub struct ExecutableSquash {
    /// The release both build on (the main head).
    pub base_release: ReleaseName,
    /// The development migrations being replaced, in order.
    pub replaced_migrations: Vec<MigrationId>,
    /// The new release's migrations in run order: merged ones built from
    /// their files with default settings, kept ones as in the catalog.
    pub migrations: Vec<Migration>,
}

/// Turn migration files read at run time into a [`Migration`] with
/// default settings (single transaction, no code).
///
/// The strings are leaked to `'static`, because [`Migration`] refers to
/// embedded files. That is fine for the short-lived squash commands, which
/// build only a handful of these.
pub(crate) fn leak_loaded_migration(loaded: &LoadedMigration, release: ReleaseName) -> Migration {
    let leak_file = |file: &LoadedSqlFile| SqlFile { file_name: leak_str(&file.file_name), sql: leak_str(&file.sql) };
    let leak_direction = |files: &LoadedDirectionFiles| DirectionFiles {
        pre: Box::leak(files.pre.iter().map(leak_file).collect::<Vec<_>>().into_boxed_slice()),
        post: Box::leak(files.post.iter().map(leak_file).collect::<Vec<_>>().into_boxed_slice()),
        abort: files.abort.as_ref().map(leak_file),
    };
    let id = leak_str(&loaded.migration_id);
    let embedded: &'static EmbeddedMigration = Box::leak(Box::new(EmbeddedMigration {
        id,
        up: leak_direction(&loaded.up),
        down: leak_direction(&loaded.down),
        depends_on: leak_declared_dependencies(&loaded.depends_on),
        copy_of: loaded.copy_of.as_deref().map(leak_str),
    }));
    Migration::new(embedded, MigrationDefinition::defaults(id), release)
}

/// The declared dependencies of a loaded migration, leaked like its files.
pub(crate) fn leak_declared_dependencies(
    declared: &[sqlx_schema_layout::DeclaredDependency],
) -> &'static [crate::migration::DeclaredDependency] {
    let leaked: Vec<crate::migration::DeclaredDependency> = declared
        .iter()
        .map(|dependency| crate::migration::DeclaredDependency {
            migration: leak_str(&dependency.migration),
            reason: leak_str(&dependency.reason),
        })
        .collect();
    Box::leak(leaked.into_boxed_slice())
}

fn leak_str(text: &str) -> &'static str {
    Box::leak(text.to_owned().into_boxed_str())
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
            migration("r1_base", &[SqlFile { file_name: "up.pre.sql", sql: "SELECT 0;" }]),
            migration("dev_a", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE a (x int)\n" }]),
            migration("dev_b", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE b (x int);" }]),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["r1_base"]),
            ReleaseDefinition::development("R1", &["dev_a", "dev_b"]),
        ];
        let catalog = MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source_directory: "",
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: &[],
            },
            migration_definitions: &[],
        })
        .unwrap();
        let draft = SquashPlanner::plan(&catalog, "r2");
        let [DraftMigration::Merged { up_sql, .. }] = &draft.migrations[..] else {
            panic!("expected one merged migration: {:?}", draft.migrations);
        };
        assert!(up_sql.contains("CREATE TABLE a (x int)\n;\n"), "{up_sql}");
        assert!(up_sql.contains("CREATE TABLE b (x int);\n") && !up_sql.contains("(x int);\n;"), "{up_sql}");
    }
}
