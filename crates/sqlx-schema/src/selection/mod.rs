//! Releases built from a selection of migrations: pick some migrations, and
//! the release gets them plus exactly what they need.
//!
//! Two kinds, decided by the parent of the new release:
//!
//! * **Main-line patch**: the parent is the main head (the release
//!   development builds on), e.g. `R3p1` on `R3`. The selected development
//!   migrations and what they need move out of development into the new
//!   release, keeping their ids; development then builds on the new release
//!   with the rest, in their old order.
//! * **Backport**: any other parent, e.g. `R2p2` on `R2p1` while the main
//!   line is at `R3`. The selected migrations and what they need that the
//!   parent's line lacks are copied under new ids (following the naming
//!   scheme, with the originals' descriptions) into the new release, each
//!   with a `[satisfies]` link to its original so no database runs the
//!   change twice.
//!
//! Planning needs only the catalog and the [`DependencyGraph`]; no database.
//!
//! Memory: backport copies read from proposal files (in
//! [`SelectionProposal::resulting_catalog`] and `accept`) are turned into catalog
//! [`Migration`](crate::Migration)s, which refer to `'static` files, so
//! their text is leaked (a few kilobytes per migration, per call). That is
//! fine for the one-shot commands this is for; a long-running program should
//! not call it in a loop.

mod proposal;

use std::collections::BTreeSet;

use crate::catalog::MigrationCatalog;
use crate::dependencies::{ClosureMember, DependencyEdge, DependencyGraph};
use crate::error::Error;
use crate::migration::MigrationId;
use crate::release::{ReleaseKind, ReleaseName};

/// What to build: a new release from a selection of migrations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionRequest {
    /// Name of the new release, e.g. `R3p1`.
    pub release_name: String,
    /// The release it builds on.
    pub parent: String,
    /// The migrations wanted in it; what they need is added. A backport
    /// copies them under new ids that follow the naming scheme (the next
    /// numbers, or the current time) and keep the originals' descriptions.
    pub migrations: Vec<String>,
}

pub use proposal::{
    AcceptedSelection, ProposedSelectionMigration, SELECTION_FILE, SelectionFile, SelectionProposal,
    SelectionVerification, VerifiedSelection,
};

/// Whether the new release continues the main line or backports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SelectionKind {
    /// On the main head; the migrations move out of development.
    MainLine,
    /// On another release; the migrations are copied there.
    Backport,
}

/// One migration of the new release.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlannedMigration {
    /// The migration as it is now.
    pub original: MigrationId,
    /// Its id in the new release: the same for a main-line patch, a new id
    /// for a backport copy.
    pub id: String,
    /// True when it was selected, false when another member needs it.
    pub selected: bool,
    /// The dependencies that pulled it in.
    pub needed_by: Vec<DependencyEdge>,
}

/// The new release, as planned.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SelectionPlan {
    /// Its name.
    pub release_name: String,
    /// The release it builds on.
    pub parent: ReleaseName,
    /// Main-line patch or backport.
    pub kind: SelectionKind,
    /// Its migrations in the order they run.
    pub migrations: Vec<PlannedMigration>,
    /// For a main-line patch: the development migrations that stay, in
    /// order. Empty for a backport.
    pub remaining_development: Vec<MigrationId>,
    /// Things a reviewer must look at; they do not stop the plan.
    pub warnings: Vec<String>,
}

impl SelectionPlan {
    /// Plan the release `request` describes.
    pub fn plan(
        catalog: &MigrationCatalog,
        graph: &DependencyGraph,
        request: &SelectionRequest,
    ) -> Result<Self, Error> {
        let target = Target::resolve(catalog, request)?;
        let selection = target.selection(catalog)?;
        let is_available = |migration: MigrationId| target.available.contains(&migration);
        let unordered = graph.closure(&selection, is_available, &[]);
        let order = run_order(catalog, unordered.iter().map(|member| member.migration))?;
        let closure = graph.closure(&selection, is_available, &order);

        let migrations = match target.kind {
            SelectionKind::MainLine => closure.into_iter().map(PlannedMigration::moved).collect(),
            SelectionKind::Backport => target.copies(catalog, closure)?,
        };
        let mut plan = SelectionPlan {
            release_name: request.release_name.clone(),
            parent: target.parent,
            kind: target.kind,
            remaining_development: target.remaining_development(catalog, &migrations),
            migrations,
            warnings: Vec::new(),
        };
        plan.warnings = [
            plan.inherited_definition_warnings(catalog),
            plan.reorder_warnings(graph, &order),
            plan.unanalysed_warnings(catalog, graph),
            plan.undefined_use_warnings(catalog, graph),
        ]
        .concat();
        Ok(plan)
    }

    /// Backport copies inherit their original's MigrationDefinition; a
    /// non-default one needs a look on the older line.
    fn inherited_definition_warnings(&self, catalog: &MigrationCatalog) -> Vec<String> {
        self.migrations
            .iter()
            .filter(|planned| planned.id != planned.original.as_str() && has_own_definition(catalog, planned.original))
            .map(|copy| {
                format!(
                    "`{}` has a MigrationDefinition (code, execution modes or tables receiving new xmin); \
                     its copy `{}` uses the same one, check that it fits {}",
                    copy.original, copy.id, self.parent
                )
            })
            .collect()
    }

    /// Migrations that now run before ones that stay in development. Only a
    /// pair touching the same object is a risk; without an analysis (graphs
    /// built from declared dependencies only) every jump is reported.
    fn reorder_warnings(&self, graph: &DependencyGraph, order: &[MigrationId]) -> Vec<String> {
        let position = |migration: MigrationId| order.iter().position(|ordered| *ordered == migration);
        let mut warnings = Vec::new();
        for moved in &self.migrations {
            let jumped = self.remaining_development.iter().filter(|stays| position(**stays) < position(moved.original));
            for stays in jumped {
                let analysed = graph.analysis(moved.original).is_some() && graph.analysis(*stays).is_some();
                let shared = graph.shared_objects(moved.original, *stays);
                if !analysed {
                    warnings
                        .push(format!("`{}` now runs before `{stays}`, which ran before it until now", moved.original));
                } else if !shared.is_empty() {
                    warnings.push(format!(
                        "`{}` now runs before `{stays}`, and both touch {}; check that the order does not matter",
                        moved.original,
                        shared.join(", ")
                    ));
                }
            }
        }
        warnings
    }

    /// Members that use tables or columns no migration on their line creates:
    /// they exist outside the migrations, and the databases of the new
    /// release's line may not have them.
    fn undefined_use_warnings(&self, catalog: &MigrationCatalog, graph: &DependencyGraph) -> Vec<String> {
        self.migrations
            .iter()
            .filter_map(|member| {
                let undefined = graph.undefined_uses(catalog, member.original);
                (!undefined.is_empty()).then(|| {
                    format!(
                        "`{}` uses {}, which no migration on its line creates; make sure the databases of {} have it",
                        member.original,
                        undefined.join(", "),
                        self.parent
                    )
                })
            })
            .collect()
    }

    /// Members with parts the SQL analysis cannot see and no declared
    /// dependencies: what they need must be checked by hand.
    fn unanalysed_warnings(&self, catalog: &MigrationCatalog, graph: &DependencyGraph) -> Vec<String> {
        let mut warnings = Vec::new();
        for member in &self.migrations {
            let not_analysed: Vec<String> = graph
                .unanalysed()
                .filter(|(migration, _)| *migration == member.original)
                .map(|(_, statement)| statement.to_string())
                .collect();
            if !not_analysed.is_empty() && catalog.migration(member.original).files.depends_on.is_empty() {
                warnings.push(format!(
                    "`{}` has parts the analysis cannot see ({}) and declares no dependencies; \
                     check by hand what it needs (and declare it in the settings file's [dependencies])",
                    member.original,
                    not_analysed.join("; ")
                ));
            }
        }
        warnings
    }
}

impl PlannedMigration {
    /// A main-line member: it keeps its id.
    fn moved(member: ClosureMember) -> Self {
        PlannedMigration {
            original: member.migration,
            id: member.migration.as_str().to_owned(),
            selected: member.selected,
            needed_by: member.needed_by,
        }
    }
}

/// What a request resolves to: the parent, the kind of release, and what the
/// parent's databases already have (directly, or through a migration that
/// satisfies it).
struct Target {
    request: SelectionRequest,
    parent: ReleaseName,
    kind: SelectionKind,
    available: BTreeSet<MigrationId>,
}

impl Target {
    /// Check the request's names and work out the parent and the kind.
    fn resolve(catalog: &MigrationCatalog, request: &SelectionRequest) -> Result<Self, Error> {
        let tree = catalog.tree();
        crate::proposal_file::check_release_name(&request.release_name)?;
        if tree.find(&request.release_name).is_some() {
            return Err(Error::refused(format!("release {} already exists", request.release_name)));
        }
        let parent = tree
            .find(&request.parent)
            .filter(|release| release.kind == ReleaseKind::Released)
            .ok_or_else(|| Error::refused(format!("`{}` is not a released release", request.parent)))?
            .name;
        if request.migrations.is_empty() {
            return Err(Error::refused("select at least one migration"));
        }
        let kind = if parent == tree.main_head() { SelectionKind::MainLine } else { SelectionKind::Backport };
        let available = tree
            .lineage(parent)
            .into_iter()
            .flat_map(|migration| {
                std::iter::once(migration).chain(catalog.migrations_made_unnecessary_by(migration).iter().copied())
            })
            .collect();
        Ok(Target { request: request.clone(), parent, kind, available })
    }

    /// The requested migrations, checked and without duplicates.
    fn selection(&self, catalog: &MigrationCatalog) -> Result<Vec<MigrationId>, Error> {
        let development = catalog.tree().release(catalog.tree().development());
        let mut selection = Vec::new();
        for id in &self.request.migrations {
            let migration =
                catalog.find_migration(id).ok_or_else(|| Error::refused(format!("there is no migration `{id}`")))?;
            if self.available.contains(&migration.id) {
                return Err(Error::refused(format!("{} already has `{id}`", self.parent)));
            }
            if self.kind == SelectionKind::MainLine && !development.migrations.contains(&migration.id) {
                return Err(Error::refused(format!(
                    "`{id}` belongs to release {}; a patch on the main head takes development migrations only",
                    migration.release
                )));
            }
            if !selection.contains(&migration.id) {
                selection.push(migration.id);
            }
        }
        Ok(selection)
    }

    /// A backport's members as copies: new ids after every existing one
    /// (by the naming scheme), with the originals' descriptions.
    fn copies(&self, catalog: &MigrationCatalog, closure: Vec<ClosureMember>) -> Result<Vec<PlannedMigration>, Error> {
        let descriptions: Vec<&str> =
            closure.iter().map(|member| sqlx_schema_layout::description_of(member.migration.as_str())).collect();
        let existing = catalog.migrations().iter().map(|migration| migration.id.as_str());
        let ids = catalog.naming().new_ids(existing, &descriptions, std::time::SystemTime::now());
        let mut copies = Vec::new();
        for (member, id) in closure.into_iter().zip(ids) {
            if !MigrationId::is_valid(&id) {
                return Err(Error::refused(format!("copy id `{id}` is not a valid migration id")));
            }
            copies.push(PlannedMigration {
                original: member.migration,
                id,
                selected: member.selected,
                needed_by: member.needed_by,
            });
        }
        Ok(copies)
    }

    /// For a main-line patch: the development migrations that stay, in order.
    fn remaining_development(&self, catalog: &MigrationCatalog, planned: &[PlannedMigration]) -> Vec<MigrationId> {
        if self.kind == SelectionKind::Backport {
            return Vec::new();
        }
        let development = catalog.tree().release(catalog.tree().development());
        development
            .migrations
            .iter()
            .copied()
            .filter(|migration| !planned.iter().any(|planned| planned.original == *migration))
            .collect()
    }
}

/// True when the migration's definition differs from the defaults in
/// anything a copy would inherit.
fn has_own_definition(catalog: &MigrationCatalog, migration: MigrationId) -> bool {
    let definition = catalog.migration(migration).definition;
    let defaults = crate::migration::MigrationDefinition::defaults(definition.id);
    definition.code.is_some()
        || definition.up != defaults.up
        || definition.down != defaults.down
        || !definition.tables_receiving_new_xmin.is_empty()
}

/// The order the given migrations run in: the lineage of the one release
/// whose line contains all of them. Members of release lines that do not
/// contain each other have no common order, and are refused.
fn run_order(
    catalog: &MigrationCatalog,
    members: impl Iterator<Item = MigrationId>,
) -> Result<Vec<MigrationId>, Error> {
    let tree = catalog.tree();
    let mut deepest: Option<ReleaseName> = None;
    for member in members {
        let release = catalog.migration(member).release;
        deepest = match deepest {
            None => Some(release),
            Some(current) if tree.is_ancestor(current, release) => Some(release),
            Some(current) if tree.is_ancestor(release, current) => Some(current),
            Some(current) => {
                return Err(Error::refused(format!(
                    "the selection needs migrations from release lines that do not contain each other \
                     ({current} and {release}); select from one line"
                )));
            }
        };
    }
    Ok(deepest.map(|release| tree.lineage(release)).unwrap_or_default())
}

impl std::fmt::Display for SelectionPlan {
    /// The new release, each migration with why it is included (and what
    /// needs it), what development keeps, and the warnings.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.kind {
            SelectionKind::MainLine => "main-line patch",
            SelectionKind::Backport => "backport",
        };
        write!(formatter, "{} on {} ({kind}):", self.release_name, self.parent)?;
        for planned in &self.migrations {
            let copy = if planned.id == planned.original.as_str() {
                String::new()
            } else {
                format!(" (copy of {})", planned.original)
            };
            let why = if planned.selected { "selected" } else { "needed" };
            write!(formatter, "\n  {}{copy}: {why}", planned.id)?;
            for edge in &planned.needed_by {
                write!(formatter, "\n      by {}: {}", edge.migration, edge.reason)?;
            }
        }
        if self.kind == SelectionKind::MainLine {
            let remaining: Vec<&str> = self.remaining_development.iter().map(|id| id.as_str()).collect();
            let remaining = if remaining.is_empty() { "nothing".to_owned() } else { remaining.join(", ") };
            write!(formatter, "\ndevelopment keeps: {remaining}")?;
        }
        for warning in &self.warnings {
            write!(formatter, "\nwarning: {warning}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{CatalogDefinition, EmbeddedMigrations};
    use crate::migration::{DeclaredDependency, DirectionFiles, EmbeddedMigration, SqlFile};
    use crate::release::{ReleaseDefinition, Satisfies};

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

    /// R1 ─┬─ R1p1 (0004_fix, a backport of 0003_fix)
    ///     └─ R2 (0002_table, 0003_fix) ── development (0005 .. 0008)
    ///
    /// 0007 needs 0005, which needs 0002; 0006 and 0008 need nothing.
    fn catalog() -> MigrationCatalog {
        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration("0001_base", &[]),
            migration("0004_fix", &[]),
            migration("0002_table", &[]),
            migration("0003_fix", &[]),
            migration("0005_column", &[on("0002_table")]),
            migration("0006_index", &[]),
            migration("0007_backfill", &[on("0005_column")]),
            migration("0008_view", &[]),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["0001_base"]),
            ReleaseDefinition::released("R2", Some("R1"), &["0002_table", "0003_fix"]),
            ReleaseDefinition::released("R1p1", Some("R1"), &["0004_fix"]),
            ReleaseDefinition::development("R2", &["0005_column", "0006_index", "0007_backfill", "0008_view"]),
        ];
        static SATISFIES: &[Satisfies] = &[Satisfies { applied_migration: "0004_fix", makes_unnecessary: "0003_fix" }];
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: SATISFIES,
                released_checksums: None,
                squashed: &[],
            },
            migration_definitions: &[],
        })
        .unwrap()
    }

    fn request(name: &str, parent: &str, migrations: &[&str]) -> SelectionRequest {
        SelectionRequest {
            release_name: name.to_owned(),
            parent: parent.to_owned(),
            migrations: migrations.iter().map(|id| (*id).to_owned()).collect(),
        }
    }

    fn ids(plan: &SelectionPlan) -> Vec<&str> {
        plan.migrations.iter().map(|planned| planned.id.as_str()).collect()
    }

    #[test]
    fn main_line_patch_takes_the_selection_and_what_it_needs_out_of_development() {
        let catalog = catalog();
        let graph = DependencyGraph::declared(&catalog);
        let plan = SelectionPlan::plan(&catalog, &graph, &request("R2p1", "R2", &["0007_backfill"])).unwrap();
        assert_eq!(plan.kind, SelectionKind::MainLine);
        assert_eq!(ids(&plan), ["0005_column", "0007_backfill"]);
        assert!(!plan.migrations[0].selected && plan.migrations[1].selected);
        let remaining: Vec<&str> = plan.remaining_development.iter().map(|id| id.as_str()).collect();
        assert_eq!(remaining, ["0006_index", "0008_view"]);
        assert_eq!(plan.warnings, ["`0007_backfill` now runs before `0006_index`, which ran before it until now"]);
    }

    #[test]
    fn backport_copies_what_the_old_line_lacks_and_skips_what_it_has() {
        let catalog = catalog();
        let graph = DependencyGraph::declared(&catalog);
        let plan = SelectionPlan::plan(&catalog, &graph, &request("R1p2", "R1p1", &["0007_backfill"])).unwrap();
        assert_eq!(plan.kind, SelectionKind::Backport);
        // 0002_table is not on the R1 line, so it is copied too.
        // The copies follow the highest id and keep the originals' descriptions.
        assert_eq!(ids(&plan), ["0009_table", "0010_column", "0011_backfill"]);
        let originals: Vec<&str> = plan.migrations.iter().map(|planned| planned.original.as_str()).collect();
        assert_eq!(originals, ["0002_table", "0005_column", "0007_backfill"]);
        assert!(plan.remaining_development.is_empty());
    }

    #[test]
    fn backport_of_a_migration_the_line_already_satisfies_is_refused() {
        let catalog = catalog();
        let graph = DependencyGraph::declared(&catalog);
        let error = SelectionPlan::plan(&catalog, &graph, &request("R1p2", "R1p1", &["0003_fix"])).unwrap_err();
        assert!(error.to_string().contains("R1p1 already has `0003_fix`"), "{error}");
    }

    #[cfg(feature = "sql-analysis")]
    #[test]
    fn a_member_using_a_table_no_migration_creates_is_reported() {
        const CREATE: &[SqlFile] = &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE person (id int);" }];
        const AUDIT: &[SqlFile] =
            &[SqlFile { file_name: "up.pre.sql", sql: "INSERT INTO audit_log (person_id) SELECT id FROM person;" }];
        static MIGRATIONS: &[EmbeddedMigration] = &[
            EmbeddedMigration {
                up: DirectionFiles { pre: CREATE, post: &[], abort: None },
                ..migration("0001_person", &[])
            },
            EmbeddedMigration {
                up: DirectionFiles { pre: AUDIT, post: &[], abort: None },
                ..migration("0002_audit", &[])
            },
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["0001_person"]),
            ReleaseDefinition::development("R1", &["0002_audit"]),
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
        let graph = DependencyGraph::for_catalog(&catalog);
        let plan = SelectionPlan::plan(&catalog, &graph, &request("R1p1", "R1", &["0002_audit"])).unwrap();
        assert!(
            plan.warnings.iter().any(|warning| warning.contains("`0002_audit` uses")
                && warning.contains("table audit_log")
                && !warning.contains("table person")),
            "{:?}",
            plan.warnings
        );
    }

    #[test]
    fn a_selection_from_two_unrelated_lines_is_refused() {
        let catalog = catalog();
        let graph = DependencyGraph::declared(&catalog);
        let error = SelectionPlan::plan(&catalog, &graph, &request("R1p2", "R1", &["0004_fix", "0006_index"]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("release lines that do not contain each other"), "{error}");
    }

    #[test]
    fn requests_that_make_no_sense_are_refused() {
        let catalog = catalog();
        let graph = DependencyGraph::declared(&catalog);
        for (request, expected) in [
            (request("R2", "R2", &["0006_index"]), "already exists"),
            (request("R2p1", "development", &["0006_index"]), "is not a released release"),
            (request("R2p1", "R2", &[]), "at least one"),
            (request("R2p1", "R2", &["0002_table"]), "R2 already has"),
            (request("R2p1", "R2", &["nothing"]), "there is no migration"),
            (request("../x", "R2", &["0006_index"]), "is not allowed in folder names"),
            (request("development", "R2", &["0006_index"]), "reserved for the development migrations"),
        ] {
            let error = SelectionPlan::plan(&catalog, &graph, &request).unwrap_err().to_string();
            assert!(error.contains(expected), "{expected:?} not in {error:?}");
        }
    }
}
