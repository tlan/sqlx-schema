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
//!   parent's line lacks are copied under new ids (`<prefix>_<number>_<name>`)
//!   into the new release, each with a `[[satisfies]]` link to its original
//!   so no database runs the change twice.
//!
//! Planning needs only the catalog and the [`DependencyGraph`]; no database.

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
    /// The migrations wanted in it; what they need is added.
    pub migrations: Vec<String>,
    /// Id prefix for the copies of a backport, e.g. `r2p2` gives
    /// `r2p2_0001_add_phone`. Not used for a main-line patch.
    pub copy_prefix: Option<String>,
}

pub use proposal::{
    AcceptedSelection, ProposedSelectionMigration, SELECTION_FILE, SelectionFile, SelectionProposal,
    SelectionVerification,
};

/// Whether the new release continues the main line or backports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionKind {
    /// On the main head; the migrations move out of development.
    MainLine,
    /// On another release; the migrations are copied there.
    Backport,
}

/// One migration of the new release.
#[derive(Clone, Debug, PartialEq, Eq)]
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
                     check by hand what it needs (and declare it in its migration.toml)",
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
        crate::squash::check_release_name(&request.release_name)?;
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
        if kind == SelectionKind::MainLine && request.copy_prefix.is_some() {
            return Err(Error::refused(format!(
                "{parent} is the main head, so this is a main-line patch, which copies nothing; \
                 drop the copy prefix, or choose an older parent for a backport"
            )));
        }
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

    /// A backport's members as copies `<prefix>_<n>_<name>`.
    fn copies(&self, catalog: &MigrationCatalog, closure: Vec<ClosureMember>) -> Result<Vec<PlannedMigration>, Error> {
        let prefix = self
            .request
            .copy_prefix
            .as_deref()
            .ok_or_else(|| Error::refused("a backport copies migrations; give an id prefix for the copies"))?;
        let mut copies = Vec::new();
        for (index, member) in closure.into_iter().enumerate() {
            let id = format!("{prefix}_{:04}_{}", index + 1, name_part(member.migration.as_str()));
            if !MigrationId::is_valid(&id) {
                return Err(Error::refused(format!(
                    "copy id `{id}` is not a valid migration id; choose another prefix"
                )));
            }
            if catalog.find_migration(&id).is_some() {
                return Err(Error::refused(format!("migration {id} already exists; choose another prefix")));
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

/// `add_phone` from `dev_0001_add_phone`: the part after a `<prefix>_<number>_`
/// head, or the whole id when it has no such head.
fn name_part(id: &str) -> &str {
    let mut parts = id.splitn(3, '_');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(_), Some(number), Some(rest)) if !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()) => rest,
        _ => id,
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

    /// R1 ─┬─ R1p1 (r1p1_0001_fix, a backport of r2_0002_fix)
    ///     └─ R2 (r2_0001_table, r2_0002_fix) ── development (dev_0001 .. dev_0004)
    ///
    /// dev_0003 needs dev_0001, which needs r2_0001; dev_0002 and dev_0004 need nothing.
    fn catalog() -> MigrationCatalog {
        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration("r1_0001_base", &[]),
            migration("r1p1_0001_fix", &[]),
            migration("r2_0001_table", &[]),
            migration("r2_0002_fix", &[]),
            migration("dev_0001_column", &[on("r2_0001_table")]),
            migration("dev_0002_index", &[]),
            migration("dev_0003_backfill", &[on("dev_0001_column")]),
            migration("dev_0004_view", &[]),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["r1_0001_base"]),
            ReleaseDefinition::released("R2", Some("R1"), &["r2_0001_table", "r2_0002_fix"]),
            ReleaseDefinition::released("R1p1", Some("R1"), &["r1p1_0001_fix"]),
            ReleaseDefinition::development(
                "R2",
                &["dev_0001_column", "dev_0002_index", "dev_0003_backfill", "dev_0004_view"],
            ),
        ];
        static SATISFIES: &[Satisfies] =
            &[Satisfies { applied_migration: "r1p1_0001_fix", makes_unnecessary: "r2_0002_fix" }];
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source_directory: "",
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: SATISFIES,
            },
            migration_definitions: &[],
        })
        .unwrap()
    }

    fn request(name: &str, parent: &str, migrations: &[&str], prefix: Option<&str>) -> SelectionRequest {
        SelectionRequest {
            release_name: name.to_owned(),
            parent: parent.to_owned(),
            migrations: migrations.iter().map(|id| (*id).to_owned()).collect(),
            copy_prefix: prefix.map(str::to_owned),
        }
    }

    fn ids(plan: &SelectionPlan) -> Vec<&str> {
        plan.migrations.iter().map(|planned| planned.id.as_str()).collect()
    }

    #[test]
    fn main_line_patch_takes_the_selection_and_what_it_needs_out_of_development() {
        let catalog = catalog();
        let graph = DependencyGraph::declared(&catalog);
        let plan = SelectionPlan::plan(&catalog, &graph, &request("R2p1", "R2", &["dev_0003_backfill"], None)).unwrap();
        assert_eq!(plan.kind, SelectionKind::MainLine);
        assert_eq!(ids(&plan), ["dev_0001_column", "dev_0003_backfill"]);
        assert!(!plan.migrations[0].selected && plan.migrations[1].selected);
        let remaining: Vec<&str> = plan.remaining_development.iter().map(|id| id.as_str()).collect();
        assert_eq!(remaining, ["dev_0002_index", "dev_0004_view"]);
        assert_eq!(
            plan.warnings,
            ["`dev_0003_backfill` now runs before `dev_0002_index`, which ran before it until now"]
        );
    }

    #[test]
    fn backport_copies_what_the_old_line_lacks_and_skips_what_it_has() {
        let catalog = catalog();
        let graph = DependencyGraph::declared(&catalog);
        let plan =
            SelectionPlan::plan(&catalog, &graph, &request("R1p2", "R1p1", &["dev_0003_backfill"], Some("r1p2")))
                .unwrap();
        assert_eq!(plan.kind, SelectionKind::Backport);
        // r2_0001_table is not on the R1 line, so it is copied too.
        assert_eq!(ids(&plan), ["r1p2_0001_table", "r1p2_0002_column", "r1p2_0003_backfill"]);
        let originals: Vec<&str> = plan.migrations.iter().map(|planned| planned.original.as_str()).collect();
        assert_eq!(originals, ["r2_0001_table", "dev_0001_column", "dev_0003_backfill"]);
        assert!(plan.remaining_development.is_empty());
    }

    #[test]
    fn backport_of_a_migration_the_line_already_satisfies_is_refused() {
        let catalog = catalog();
        let graph = DependencyGraph::declared(&catalog);
        let error = SelectionPlan::plan(&catalog, &graph, &request("R1p2", "R1p1", &["r2_0002_fix"], Some("r1p2")))
            .unwrap_err();
        assert!(error.to_string().contains("R1p1 already has `r2_0002_fix`"), "{error}");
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
                ..migration("r1_person", &[])
            },
            EmbeddedMigration {
                up: DirectionFiles { pre: AUDIT, post: &[], abort: None },
                ..migration("dev_audit", &[])
            },
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["r1_person"]),
            ReleaseDefinition::development("R1", &["dev_audit"]),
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
        let graph = DependencyGraph::for_catalog(&catalog);
        let plan = SelectionPlan::plan(&catalog, &graph, &request("R1p1", "R1", &["dev_audit"], None)).unwrap();
        assert!(
            plan.warnings.iter().any(|warning| warning.contains("`dev_audit` uses")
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
        let error = SelectionPlan::plan(
            &catalog,
            &graph,
            &request("R1p2", "R1", &["r1p1_0001_fix", "dev_0002_index"], Some("r1p2")),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("release lines that do not contain each other"), "{error}");
    }

    #[test]
    fn requests_that_make_no_sense_are_refused() {
        let catalog = catalog();
        let graph = DependencyGraph::declared(&catalog);
        for (request, expected) in [
            (request("R2", "R2", &["dev_0002_index"], None), "already exists"),
            (request("R2p1", "development", &["dev_0002_index"], None), "is not a released release"),
            (request("R2p1", "R2", &[], None), "at least one"),
            (request("R2p1", "R2", &["r2_0001_table"], None), "R2 already has"),
            (request("R2p1", "R2", &["nothing"], None), "there is no migration"),
            (request("R1p2", "R1p1", &["dev_0002_index"], None), "give an id prefix"),
            (request("R2p1", "R2", &["dev_0002_index"], Some("r2p1")), "drop the copy prefix"),
            (request("../x", "R2", &["dev_0002_index"], None), "may only contain"),
        ] {
            let error = SelectionPlan::plan(&catalog, &graph, &request).unwrap_err().to_string();
            assert!(error.contains(expected), "{expected:?} not in {error:?}");
        }
    }

    #[test]
    fn name_part_drops_the_prefix_and_number() {
        assert_eq!(name_part("dev_0001_add_phone"), "add_phone");
        assert_eq!(name_part("r2p1_12_fix"), "fix");
        assert_eq!(name_part("cleanup"), "cleanup");
        assert_eq!(name_part("dev_x_add"), "dev_x_add");
    }
}
