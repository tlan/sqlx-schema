//! The catalog: every migration, the release tree and the `satisfies` links,
//! validated together.

use std::collections::{HashMap, HashSet};
use std::fmt;

use sqlx_schema_layout::Problems;

use crate::migration::{Direction, EmbeddedMigration, ExecutionMode, Migration, MigrationDefinition, MigrationId};
use crate::release::{ReleaseDefinition, ReleaseName, ReleaseTree, Satisfies};

/// A migrations directory as embedded by
/// [`embed_migrations!`](crate::embed_migrations): the SQL of every
/// migration and the release tree from `releases.toml`.
#[derive(Clone, Copy, Debug)]
pub struct EmbeddedMigrations {
    /// Absolute path of the migrations directory when the crate was built;
    /// the default place for `squash` proposals and `releases.toml` edits.
    pub source_directory: &'static str,
    /// Every migration directory, sorted by id.
    pub migrations: &'static [EmbeddedMigration],
    /// In release order; exactly one development release.
    pub releases: &'static [ReleaseDefinition],
    /// Pairs of migrations that make the same change on two release lines.
    pub satisfies: &'static [Satisfies],
}

/// Everything an application declares about its migrations.
#[derive(Clone, Copy)]
pub struct CatalogDefinition {
    /// Produced by `embed_migrations!("migrations")`.
    pub embedded: EmbeddedMigrations,
    /// Migrations that differ from [`MigrationDefinition::defaults`]: execution
    /// modes, Rust code, tables receiving new `xmin`.
    pub migration_definitions: &'static [MigrationDefinition],
}

/// Problems found while validating a catalog.
#[derive(Debug, Clone, thiserror::Error)]
pub struct CatalogError {
    /// Every problem found, so all of them can be fixed in one go.
    pub problems: Vec<String>,
}

impl fmt::Display for CatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(formatter, "the migration catalog is invalid:")?;
        for problem in &self.problems {
            writeln!(formatter, "  - {problem}")?;
        }
        Ok(())
    }
}

/// The validated set of migrations and releases.
#[derive(Debug)]
pub struct MigrationCatalog {
    migrations: Vec<Migration>,
    index_by_id: HashMap<MigrationId, usize>,
    tree: ReleaseTree,
    /// applied migration -> migrations it makes unnecessary
    satisfies: HashMap<MigrationId, Vec<MigrationId>>,
    /// Where the migrations directory was when the application was built.
    source_directory: &'static str,
}

impl MigrationCatalog {
    /// Validate the definition and resolve every migration.
    pub fn build(definition: CatalogDefinition) -> Result<Self, CatalogError> {
        let tree = ReleaseTree::build(definition.embedded.releases).map_err(|problems| CatalogError { problems })?;
        let mut builder = CatalogBuilder::new(definition, tree);
        builder.resolve_migrations();
        builder.check_every_directory_listed();
        builder.validate_declared_dependencies();
        builder.validate_copies();
        builder.finish()
    }

    /// The migrations directory (with `releases.toml`) as it was when the
    /// application was built; empty for catalogs not built from
    /// `embed_migrations!`.
    pub fn source_directory(&self) -> &'static str {
        self.source_directory
    }

    /// The validated release tree.
    pub fn tree(&self) -> &ReleaseTree {
        &self.tree
    }

    /// All migrations, grouped by release in declaration order.
    pub fn migrations(&self) -> &[Migration] {
        &self.migrations
    }

    /// The migration with `id`.
    ///
    /// # Panics
    ///
    /// If the catalog has no such migration; use
    /// [`MigrationCatalog::find_migration`] for ids from outside the catalog.
    pub fn migration(&self, id: MigrationId) -> &Migration {
        &self.migrations[self.index_by_id[&id]]
    }

    /// Look up a migration by the text stored in the database.
    pub fn find_migration(&self, id: &str) -> Option<&Migration> {
        self.migrations.iter().find(|migration| migration.id.as_str() == id)
    }

    /// Look up a release by name.
    pub fn find_release(&self, name: &str) -> Option<ReleaseName> {
        self.tree.find(name).map(|release| release.name)
    }

    /// Migrations that `applied` makes unnecessary.
    pub fn migrations_made_unnecessary_by(&self, applied: MigrationId) -> &[MigrationId] {
        self.satisfies.get(&applied).map_or(&[], Vec::as_slice)
    }

    /// All `(applied, made unnecessary)` pairs.
    pub fn satisfies_pairs(&self) -> impl Iterator<Item = (MigrationId, MigrationId)> + '_ {
        self.satisfies.iter().flat_map(|(applied, targets)| targets.iter().map(move |target| (*applied, *target)))
    }

    /// True when the migration takes part in a `satisfies` link (either side).
    pub fn is_linked_by_satisfies(&self, migration: MigrationId) -> bool {
        self.satisfies_pairs().any(|(applied, target)| applied == migration || target == migration)
    }
}

/// Builds a [`MigrationCatalog`], collecting every problem on the way.
struct CatalogBuilder {
    definition: CatalogDefinition,
    tree: ReleaseTree,
    problems: Problems,
    embedded_by_id: HashMap<&'static str, &'static EmbeddedMigration>,
    definitions_by_id: HashMap<&'static str, MigrationDefinition>,
    migrations: Vec<Migration>,
    index_by_id: HashMap<MigrationId, usize>,
}

impl CatalogBuilder {
    fn new(definition: CatalogDefinition, tree: ReleaseTree) -> Self {
        let mut builder = CatalogBuilder {
            definition,
            tree,
            problems: Problems::new(),
            embedded_by_id: HashMap::new(),
            definitions_by_id: HashMap::new(),
            migrations: Vec::new(),
            index_by_id: HashMap::new(),
        };
        builder.index_embedded_migrations();
        builder.index_migration_definitions();
        builder
    }

    fn index_embedded_migrations(&mut self) {
        for migration in self.definition.embedded.migrations {
            if !MigrationId::is_valid(migration.id) {
                self.problems.push(format!(
                    "migration id `{}` may only contain lowercase letters, digits and `_`",
                    migration.id
                ));
            }
            if self.embedded_by_id.insert(migration.id, migration).is_some() {
                self.problems.push(format!("migration `{}` is embedded twice", migration.id));
            }
        }
    }

    fn index_migration_definitions(&mut self) {
        for definition in self.definition.migration_definitions {
            if !self.embedded_by_id.contains_key(definition.id) {
                self.problems.push(format!("migration definition `{}` has no migration directory", definition.id));
            }
            if self.definitions_by_id.insert(definition.id, *definition).is_some() {
                self.problems.push(format!("migration `{}` has two definitions", definition.id));
            }
        }
    }

    /// Every migration the releases list, with its files and definition,
    /// in release order.
    fn resolve_migrations(&mut self) {
        for release in self.tree.releases() {
            for migration_id in &release.migrations {
                if self.index_by_id.contains_key(migration_id) {
                    self.problems.push(format!("migration `{migration_id}` is listed in more than one release"));
                    continue;
                }
                let Some(files) = self.embedded_by_id.get(migration_id.as_str()).copied() else {
                    self.problems.push(format!(
                        "release `{}` lists migration `{migration_id}` but there is no such migration directory",
                        release.name
                    ));
                    continue;
                };
                let migration = Migration::new(files, self.definition_for(files), release.name);
                self.problems.extend(configuration_problems(&migration));
                self.index_by_id.insert(*migration_id, self.migrations.len());
                self.migrations.push(migration);
            }
        }
    }

    /// The application's definition of `files`, else the one a backport copy
    /// inherits, else the defaults.
    ///
    /// A backport copy (`copy_of` in its `migration.toml`, written by `release
    /// propose`) is the same change as its original, so when the application
    /// gives it no definition of its own it runs the same way and with the same
    /// code. Only that explicit marker counts: two hand-written migrations
    /// linked by `[[satisfies]]` may be written differently for their lines.
    fn definition_for(&self, files: &'static EmbeddedMigration) -> MigrationDefinition {
        let inherited = || {
            let original = self.definitions_by_id.get(files.copy_of?)?;
            Some(MigrationDefinition { id: files.id, ..*original })
        };
        self.definitions_by_id
            .get(files.id)
            .copied()
            .or_else(inherited)
            .unwrap_or_else(|| MigrationDefinition::defaults(files.id))
    }

    fn check_every_directory_listed(&mut self) {
        for id in self.embedded_by_id.keys() {
            if !self.index_by_id.contains_key(&MigrationId::new(id)) {
                self.problems.push(format!("migration directory `{id}` is not listed in any release"));
            }
        }
    }

    /// Every declared dependency names a migration that runs earlier on the
    /// same release line: earlier in the release, or in an ancestor release.
    fn validate_declared_dependencies(&mut self) {
        for release in self.tree.releases() {
            let lineage = self.tree.lineage(release.name);
            for migration_id in &release.migrations {
                let Some(&index) = self.index_by_id.get(migration_id) else { continue };
                let position =
                    lineage.iter().position(|id| id == migration_id).expect("a release's migration is in its lineage");
                for dependency in self.migrations[index].files.depends_on {
                    let runs_before = lineage[..position].iter().any(|id| id.as_str() == dependency.migration);
                    if runs_before {
                        continue;
                    }
                    let problem = if !self.index_by_id.contains_key(&MigrationId::new(dependency.migration)) {
                        "there is no such migration".to_owned()
                    } else if lineage.iter().any(|id| id.as_str() == dependency.migration) {
                        "it runs later; move it earlier or drop the dependency".to_owned()
                    } else {
                        format!("it is not on the release line of {} (backport it to this line first)", release.name)
                    };
                    self.problems.push(format!(
                        "migration `{migration_id}` declares a dependency on `{}`, but {problem}",
                        dependency.migration
                    ));
                }
            }
        }
    }

    fn validate_copies(&mut self) {
        for migration in &self.migrations {
            if let Some(original) = migration.files.copy_of
                && !self.index_by_id.contains_key(&MigrationId::new(original))
            {
                self.problems
                    .push(format!("migration `{}` is a copy of `{original}`, which does not exist", migration.id));
            }
        }
    }

    /// applied migration -> the migrations it makes unnecessary.
    fn resolve_satisfies(&mut self) -> HashMap<MigrationId, Vec<MigrationId>> {
        let mut satisfies: HashMap<MigrationId, Vec<MigrationId>> = HashMap::new();
        let mut seen = HashSet::new();
        for declaration in self.definition.embedded.satisfies {
            let applied = MigrationId::new(declaration.applied_migration);
            let target = MigrationId::new(declaration.makes_unnecessary);
            let (Some(applied_index), Some(target_index)) =
                (self.index_by_id.get(&applied), self.index_by_id.get(&target))
            else {
                self.problems.push(format!("satisfies `{applied}` -> `{target}` refers to an unknown migration"));
                continue;
            };
            if !seen.insert((applied, target)) {
                self.problems.push(format!("satisfies `{applied}` -> `{target}` is declared twice"));
                continue;
            }
            let applied_release = self.migrations[*applied_index].release;
            let target_release = self.migrations[*target_index].release;
            if self.tree.is_ancestor(applied_release, target_release)
                || self.tree.is_ancestor(target_release, applied_release)
            {
                self.problems.push(format!(
                    "satisfies `{applied}` -> `{target}`: both migrations are on the same release line \
                     ({applied_release} and {target_release}); a link is only needed between different lines"
                ));
                continue;
            }
            satisfies.entry(applied).or_default().push(target);
        }
        satisfies
    }

    fn finish(mut self) -> Result<MigrationCatalog, CatalogError> {
        let satisfies = self.resolve_satisfies();
        let catalog = MigrationCatalog {
            migrations: self.migrations,
            index_by_id: self.index_by_id,
            tree: self.tree,
            satisfies,
            source_directory: self.definition.embedded.source_directory,
        };
        self.problems.into_result(catalog, |problems| CatalogError { problems })
    }
}

/// Problems with a single migration's configuration.
fn configuration_problems(migration: &Migration) -> Vec<String> {
    let mut problems = Vec::new();
    let id = migration.id;
    if migration.files.up.has_no_work_files() && !migration.has_code() {
        problems.push(format!("migration `{id}` does nothing: it has no up.pre/up.post files and no code"));
    }
    for direction in [Direction::Up, Direction::Down] {
        let mode = migration.mode(direction);
        let files = migration.direction_files(direction);
        let place = format!("migration `{id}` {direction}");

        if direction == Direction::Down && !migration.is_reversible() {
            if mode != ExecutionMode::SingleTransaction {
                problems.push(format!("{place}: configured as phased but the migration has no down files"));
            }
            if files.abort.is_some() {
                problems.push(format!("{place}: has down.abort.sql but no down files"));
            }
            continue;
        }
        if let ExecutionMode::Phased { resumable: false, abortable: false } = mode {
            problems.push(format!(
                "{place}: phased but neither resumable nor abortable, so a crash would need manual repair"
            ));
        }
        if mode.is_abortable() && files.abort.is_none() && !migration.has_code() {
            problems
                .push(format!("{place}: abortable but has neither {direction}.abort.sql nor code with an abort step"));
        }
        if files.abort.is_some() && !mode.is_abortable() {
            problems.push(format!("{place}: has {direction}.abort.sql but is not configured as abortable"));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration::{DeclaredDependency, DirectionFiles, SqlFile};

    const SQL: &[SqlFile] = &[SqlFile { file_name: "up.pre.sql", sql: "SELECT 1;" }];

    const fn migration(id: &'static str, depends_on: &'static [DeclaredDependency]) -> EmbeddedMigration {
        EmbeddedMigration {
            id,
            up: DirectionFiles { pre: SQL, post: &[], abort: None },
            down: DirectionFiles::EMPTY,
            depends_on,
            copy_of: None,
        }
    }

    const fn on(migration: &'static str) -> DeclaredDependency {
        DeclaredDependency { migration, reason: "test" }
    }

    /// R1 (a, b) ── R1p1 (fix) and R1 ── R2 (c, d) ── development (e).
    fn build(migrations: &'static [EmbeddedMigration]) -> Result<MigrationCatalog, CatalogError> {
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["a", "b"]),
            ReleaseDefinition::released("R1p1", Some("R1"), &["fix"]),
            ReleaseDefinition::released("R2", Some("R1"), &["c", "d"]),
            ReleaseDefinition::development("R2", &["e"]),
        ];
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations { source_directory: "", migrations, releases: RELEASES, satisfies: &[] },
            migration_definitions: &[],
        })
    }

    #[test]
    fn only_a_marked_backport_copy_inherits_the_original_definition() {
        use crate::migration::ExecutionMode;
        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration("a", &[]),
            migration("b", &[]),
            EmbeddedMigration { copy_of: Some("d"), ..migration("fix", &[]) },
            migration("c", &[]),
            migration("d", &[]),
            migration("e", &[]),
            migration("hand_written", &[]),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["a", "b"]),
            ReleaseDefinition::released("R1p1", Some("R1"), &["fix", "hand_written"]),
            ReleaseDefinition::released("R2", Some("R1"), &["c", "d"]),
            ReleaseDefinition::development("R2", &["e"]),
        ];
        static SATISFIES: &[Satisfies] = &[
            Satisfies { applied_migration: "fix", makes_unnecessary: "d" },
            Satisfies { applied_migration: "hand_written", makes_unnecessary: "c" },
        ];
        static DEFINITIONS: &[MigrationDefinition] = &[
            MigrationDefinition {
                up: ExecutionMode::Phased { resumable: true, abortable: false },
                tables_receiving_new_xmin: &["document"],
                ..MigrationDefinition::defaults("d")
            },
            MigrationDefinition {
                up: ExecutionMode::Phased { resumable: true, abortable: false },
                ..MigrationDefinition::defaults("c")
            },
        ];
        let catalog = MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source_directory: "",
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: SATISFIES,
            },
            migration_definitions: DEFINITIONS,
        })
        .unwrap();
        let copy = catalog.find_migration("fix").unwrap();
        assert_eq!(copy.definition.id, "fix");
        assert_eq!(copy.definition.up, ExecutionMode::Phased { resumable: true, abortable: false });
        assert_eq!(copy.definition.tables_receiving_new_xmin, ["document"]);
        // Linked by satisfies but not marked as a copy: no inheritance.
        assert_eq!(catalog.find_migration("hand_written").unwrap().definition.up, ExecutionMode::SingleTransaction);
    }

    #[test]
    fn dependencies_on_earlier_migrations_of_the_line_are_valid() {
        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration("a", &[]),
            migration("b", &[on("a")]),
            migration("fix", &[on("b")]),
            migration("c", &[]),
            migration("d", &[on("c"), on("a")]),
            migration("e", &[on("d")]),
        ];
        build(MIGRATIONS).unwrap();
    }

    #[test]
    fn dependencies_that_run_later_or_elsewhere_or_nowhere_are_refused() {
        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration("a", &[on("b")]),
            migration("b", &[]),
            migration("fix", &[on("c")]),
            migration("c", &[on("nothing")]),
            migration("d", &[]),
            migration("e", &[]),
        ];
        let problems = build(MIGRATIONS).unwrap_err().problems.join("\n");
        for expected in [
            "`a` declares a dependency on `b`, but it runs later",
            "`fix` declares a dependency on `c`, but it is not on the release line of R1p1",
            "`c` declares a dependency on `nothing`, but there is no such migration",
        ] {
            assert!(problems.contains(expected), "{expected:?} not in:\n{problems}");
        }
    }
}
