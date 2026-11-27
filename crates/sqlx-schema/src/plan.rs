//! Upgrade planning over the release tree. Pure computation, no database.
//!
//! A database is described by the set of migrations it has applied. The plan to
//! a target release is the target's lineage minus the migrations already applied
//! or made unnecessary by an applied migration (`satisfies`), in lineage order.

use std::collections::BTreeSet;
use std::fmt;

use crate::catalog::MigrationCatalog;
use crate::migration::MigrationId;
use crate::release::{ReleaseKind, ReleaseName};

/// The migrations a database has applied, as known to the catalog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppliedMigrationSet {
    known: BTreeSet<MigrationId>,
    /// Applied migration ids that the catalog does not contain.
    not_in_catalog: BTreeSet<String>,
}

impl AppliedMigrationSet {
    /// The migrations a database built exactly to `release` has applied.
    pub fn for_release(catalog: &MigrationCatalog, release: ReleaseName) -> Self {
        AppliedMigrationSet {
            known: catalog.tree().lineage(release).into_iter().collect(),
            not_in_catalog: BTreeSet::new(),
        }
    }

    /// From the migration ids stored in a database.
    pub fn from_database_ids<'text>(catalog: &MigrationCatalog, ids: impl IntoIterator<Item = &'text str>) -> Self {
        let mut set = AppliedMigrationSet::default();
        for id in ids {
            match catalog.find_migration(id) {
                Some(migration) => {
                    set.known.insert(migration.id);
                }
                None => {
                    set.not_in_catalog.insert(id.to_owned());
                }
            }
        }
        set
    }

    /// Record `migration` as applied (e.g. after running it).
    pub fn insert(&mut self, migration: MigrationId) {
        self.known.insert(migration);
    }

    /// Record `migration` as no longer applied (e.g. after reverting it).
    pub fn remove(&mut self, migration: MigrationId) {
        self.known.remove(&migration);
    }

    /// Whether `migration` itself is applied. A migration only made
    /// unnecessary by another one does not count; see
    /// [`AppliedMigrationSet::satisfying_migration`].
    pub fn contains(&self, migration: MigrationId) -> bool {
        self.known.contains(&migration)
    }

    /// Whether nothing at all is applied, counting migrations the catalog
    /// does not know.
    pub fn is_empty(&self) -> bool {
        self.known.is_empty() && self.not_in_catalog.is_empty()
    }

    /// The applied migrations the catalog knows, in id order (not the order
    /// they ran in).
    pub fn known_migrations(&self) -> impl Iterator<Item = MigrationId> + '_ {
        self.known.iter().copied()
    }

    /// Applied migration ids the catalog does not contain, typically from a
    /// newer release that ran on the database.
    pub fn migrations_not_in_catalog(&self) -> impl Iterator<Item = &str> {
        self.not_in_catalog.iter().map(String::as_str)
    }

    /// The applied migration that satisfies `migration`: itself if applied, else an
    /// applied migration declared to make it unnecessary.
    pub fn satisfying_migration(&self, catalog: &MigrationCatalog, migration: MigrationId) -> Option<MigrationId> {
        if self.known.contains(&migration) {
            return Some(migration);
        }
        self.known.iter().copied().find(|applied| catalog.migrations_made_unnecessary_by(*applied).contains(&migration))
    }
}

/// Why no plan exists.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    /// The requested target release is not in the catalog.
    #[error("unknown release `{0}`")]
    UnknownRelease(String),
    /// The database has migrations this catalog does not contain: a newer
    /// release ran on it, and only that release (or a later one) can plan.
    #[error("the database has migrations this release does not know: {}; upgrade with a newer release", join(.0))]
    MigrationsNotInCatalog(Vec<String>),
    /// The database has migrations outside the target's lineage that no
    /// target migration replaces, so reaching the target would leave them
    /// behind: the database is on another release line (e.g. a patch
    /// release whose fix the target does not carry yet).
    #[error(
        "the database has migrations that are not part of release {target} and that no migration of it replaces: {}; \
         it is on another release line, so upgrade to a release that includes those changes",
        join(.migrations)
    )]
    MigrationsNotOnTargetLine {
        /// The requested release.
        target: ReleaseName,
        /// The applied migrations that do not belong to `target`.
        migrations: Vec<MigrationId>,
    },
    /// A later migration of the target's lineage is applied while an earlier
    /// one is not. Migrations never run out of order, so the stored state
    /// was changed by other means.
    #[error(
        "the database has migration {applied} applied but not the earlier migration {missing} of release {target}; fix the state by hand"
    )]
    OutOfOrder {
        /// The requested release.
        target: ReleaseName,
        /// The applied migration that comes after `missing`.
        applied: MigrationId,
        /// The first lineage migration that is not applied.
        missing: MigrationId,
    },
}

fn join<T: fmt::Display>(items: &[T]) -> String {
    items.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

/// A migration of the target that will not run because another applied migration
/// already made the same change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkippedMigration {
    /// The target's migration that will not run.
    pub migration: MigrationId,
    /// The applied migration that already made its change (see [`crate::Satisfies`]).
    pub satisfied_by: MigrationId,
}

/// The migrations to run, in order, to bring a database to `target`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpgradePlan {
    /// The release the database will be at afterwards.
    pub target: ReleaseName,
    /// The migrations to run, in lineage order.
    pub migrations_to_apply: Vec<MigrationId>,
    /// Migrations of the target that will not run because an applied
    /// migration already made the same change.
    pub skipped_migrations: Vec<SkippedMigration>,
}

impl UpgradePlan {
    /// Compute the plan from `applied` to `target`.
    pub fn compute(
        catalog: &MigrationCatalog,
        applied: &AppliedMigrationSet,
        target: ReleaseName,
    ) -> Result<Self, PlanError> {
        if !applied.not_in_catalog.is_empty() {
            return Err(PlanError::MigrationsNotInCatalog(applied.not_in_catalog.iter().cloned().collect()));
        }
        let lineage = catalog.tree().lineage(target);

        let stray: Vec<MigrationId> = applied
            .known_migrations()
            .filter(|migration| !lineage.contains(migration))
            .filter(|migration| {
                !catalog
                    .migrations_made_unnecessary_by(*migration)
                    .iter()
                    .any(|target_migration| lineage.contains(target_migration))
            })
            .collect();
        if !stray.is_empty() {
            return Err(PlanError::MigrationsNotOnTargetLine { target, migrations: stray });
        }

        let mut migrations_to_apply = Vec::new();
        let mut skipped_migrations = Vec::new();
        for migration in &lineage {
            match applied.satisfying_migration(catalog, *migration) {
                Some(satisfied_by) if satisfied_by != *migration => {
                    skipped_migrations.push(SkippedMigration { migration: *migration, satisfied_by })
                }
                Some(_) => {
                    // Applied after an earlier lineage migration that is still missing.
                    if let Some(missing) = migrations_to_apply.first() {
                        return Err(PlanError::OutOfOrder { target, applied: *migration, missing: *missing });
                    }
                }
                None => migrations_to_apply.push(*migration),
            }
        }
        Ok(UpgradePlan { target, migrations_to_apply, skipped_migrations })
    }

    /// Whether the database is already at the target (skipped migrations
    /// do not count).
    pub fn is_empty(&self) -> bool {
        self.migrations_to_apply.is_empty()
    }
}

/// Which release a database is at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleaseMatch {
    /// No migrations applied.
    Empty,
    /// Exactly the migrations of this release.
    Exactly(ReleaseName),
    /// Part way between releases, e.g. during an upgrade.
    Between {
        /// The deepest release whose whole lineage is applied (or made
        /// unnecessary), if any.
        last_complete_release: Option<ReleaseName>,
        /// Applied migrations beyond that release.
        additional_migrations: Vec<MigrationId>,
    },
    /// Has migrations the catalog does not know (a newer release ran on it).
    HasUnknownMigrations(Vec<String>),
}

impl ReleaseMatch {
    /// Identify the release `applied` matches.
    ///
    /// When several releases match exactly (e.g. `development` with no
    /// migrations of its own and its parent), a released release is
    /// preferred over development, then the deeper one in the tree, then
    /// the one declared later.
    pub fn identify(catalog: &MigrationCatalog, applied: &AppliedMigrationSet) -> Self {
        if applied.is_empty() {
            return ReleaseMatch::Empty;
        }
        if !applied.not_in_catalog.is_empty() {
            return ReleaseMatch::HasUnknownMigrations(applied.not_in_catalog.iter().cloned().collect());
        }
        let tree = catalog.tree();
        let depth = |release: ReleaseName| tree.path_from_root(release).len();

        let exact = tree
            .releases()
            .iter()
            .filter(|release| UpgradePlan::compute(catalog, applied, release.name).is_ok_and(|plan| plan.is_empty()))
            .max_by_key(|release| {
                (release.kind == ReleaseKind::Released, depth(release.name), release.declaration_order)
            });
        if let Some(release) = exact {
            return ReleaseMatch::Exactly(release.name);
        }

        let last_complete_release = tree
            .releases()
            .iter()
            .filter(|release| {
                tree.lineage(release.name)
                    .iter()
                    .all(|migration| applied.satisfying_migration(catalog, *migration).is_some())
            })
            .max_by_key(|release| (depth(release.name), release.declaration_order))
            .map(|release| release.name);
        let covered = last_complete_release.map(|release| tree.lineage(release)).unwrap_or_default();
        let additional_migrations = applied
            .known_migrations()
            .filter(|migration| !covered.contains(migration))
            .filter(|migration| {
                !catalog.migrations_made_unnecessary_by(*migration).iter().any(|target| covered.contains(target))
            })
            .collect();
        ReleaseMatch::Between { last_complete_release, additional_migrations }
    }
}

impl fmt::Display for ReleaseMatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReleaseMatch::Empty => formatter.write_str("empty (no migrations applied)"),
            ReleaseMatch::Exactly(release) => write!(formatter, "{release}"),
            ReleaseMatch::Between { last_complete_release: Some(release), additional_migrations } => {
                write!(formatter, "between releases: {release} plus {}", join(additional_migrations))
            }
            ReleaseMatch::Between { last_complete_release: None, additional_migrations } => {
                write!(formatter, "between releases: no complete release, migrations {}", join(additional_migrations))
            }
            ReleaseMatch::HasUnknownMigrations(migrations) => {
                write!(formatter, "unknown to this release (has migrations {})", join(migrations))
            }
        }
    }
}

/// An upgrade that is possible between two releases.
#[derive(Clone, Debug)]
pub struct Route {
    /// The release the database starts at.
    pub from: ReleaseName,
    /// The release it reaches.
    pub to: ReleaseName,
    /// The migrations the upgrade runs.
    pub plan: UpgradePlan,
}

/// A release whose databases cannot reach the main head.
#[derive(Clone, Debug)]
pub struct StrandedRelease {
    /// The release whose databases are stranded.
    pub release: ReleaseName,
    /// Why the main head is unreachable.
    pub reason: PlanError,
    /// The development release already carries the missing forward-port, so
    /// the next release will fix it.
    pub development_carries_forward_port: bool,
}

/// Every possible upgrade between releases, and releases left without a
/// way to the main head.
#[derive(Clone, Debug)]
pub struct ReachabilityReport {
    /// Every non-empty upgrade from a released release to a release that is
    /// not its ancestor (including development).
    pub routes: Vec<Route>,
    /// Released releases from which the main head cannot be reached.
    pub stranded_releases: Vec<StrandedRelease>,
}

impl ReachabilityReport {
    /// Plan every upgrade from every released release.
    pub fn compute(catalog: &MigrationCatalog) -> Self {
        let tree = catalog.tree();
        let main_head = tree.main_head();
        let mut routes = Vec::new();
        let mut stranded_releases = Vec::new();

        let released = tree.releases().iter().filter(|release| release.kind == ReleaseKind::Released);
        for start in released {
            let applied = AppliedMigrationSet::for_release(catalog, start.name);
            for target in tree.releases() {
                if target.name == start.name || tree.is_ancestor(target.name, start.name) {
                    continue;
                }
                if let Ok(plan) = UpgradePlan::compute(catalog, &applied, target.name)
                    && !plan.is_empty()
                {
                    routes.push(Route { from: start.name, to: target.name, plan });
                }
            }
            if start.name != main_head
                && let Err(reason) = UpgradePlan::compute(catalog, &applied, main_head)
            {
                let development_carries_forward_port =
                    UpgradePlan::compute(catalog, &applied, tree.development()).is_ok();
                stranded_releases.push(StrandedRelease {
                    release: start.name,
                    reason,
                    development_carries_forward_port,
                });
            }
        }
        ReachabilityReport { routes, stranded_releases }
    }

    /// Stranded releases that not even development rescues are errors.
    pub fn has_errors(&self) -> bool {
        self.stranded_releases.iter().any(|stranded| !stranded.development_carries_forward_port)
    }

    /// The upgrade from `from` to `to`, if one is possible and not empty.
    pub fn route(&self, from: ReleaseName, to: ReleaseName) -> Option<&Route> {
        self.routes.iter().find(|route| route.from == from && route.to == to)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::catalog::{CatalogDefinition, EmbeddedMigrations};
    use crate::migration::{DirectionFiles, EmbeddedMigration, SqlFile};
    use crate::release::{ReleaseDefinition, Satisfies};

    const SQL: &[SqlFile] = &[SqlFile { file_name: "up.pre.sql", sql: "SELECT 1;" }];

    const fn migration(id: &'static str) -> EmbeddedMigration {
        EmbeddedMigration {
            id,
            up: DirectionFiles { pre: SQL, post: &[], abort: None },
            down: DirectionFiles::EMPTY,
            depends_on: &[],
            copy_of: None,
        }
    }

    static MIGRATIONS: &[EmbeddedMigration] = &[
        migration("a"),
        migration("p1"),
        migration("p2"),
        migration("x1"),
        migration("m2"),
        migration("x2"),
        migration("m3"),
        migration("dev1"),
    ];

    static RELEASES: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["a"]),
        ReleaseDefinition::released("R1p1", Some("R1"), &["p1"]),
        ReleaseDefinition::released("R1p2", Some("R1p1"), &["p2"]),
        ReleaseDefinition::released("R2", Some("R1p2"), &["m2"]),
        ReleaseDefinition::released("R1p3", Some("R1p2"), &["x1"]),
        ReleaseDefinition::released("R2p1", Some("R2"), &["x2"]),
        ReleaseDefinition::released("R3", Some("R2p1"), &["m3"]),
        ReleaseDefinition::development("R3", &["dev1"]),
    ];

    static SATISFIES: &[Satisfies] = &[Satisfies { applied_migration: "x1", makes_unnecessary: "x2" }];

    pub(crate) fn scenario_catalog() -> MigrationCatalog {
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source_directory: "",
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: SATISFIES,
            },
            migration_definitions: &[],
        })
        .expect("valid catalog")
    }

    fn release(catalog: &MigrationCatalog, name: &str) -> ReleaseName {
        catalog.find_release(name).unwrap()
    }

    fn ids(migrations: &[MigrationId]) -> Vec<&str> {
        migrations.iter().map(|migration| migration.as_str()).collect()
    }

    #[test]
    fn plan_from_patch_line_skips_satisfied_migration() {
        let catalog = scenario_catalog();
        let applied = AppliedMigrationSet::for_release(&catalog, release(&catalog, "R1p3"));
        let plan = UpgradePlan::compute(&catalog, &applied, release(&catalog, "R3")).unwrap();
        assert_eq!(ids(&plan.migrations_to_apply), ["m2", "m3"]);
        assert_eq!(
            plan.skipped_migrations,
            [SkippedMigration { migration: MigrationId::new("x2"), satisfied_by: MigrationId::new("x1") }]
        );
    }

    #[test]
    fn plan_from_root() {
        let catalog = scenario_catalog();
        let applied = AppliedMigrationSet::for_release(&catalog, release(&catalog, "R1"));
        let plan = UpgradePlan::compute(&catalog, &applied, release(&catalog, "R3")).unwrap();
        assert_eq!(ids(&plan.migrations_to_apply), ["p1", "p2", "m2", "x2", "m3"]);
    }

    #[test]
    fn patch_released_after_major_cannot_go_to_unpatched_major() {
        let catalog = scenario_catalog();
        let applied = AppliedMigrationSet::for_release(&catalog, release(&catalog, "R1p3"));
        let error = UpgradePlan::compute(&catalog, &applied, release(&catalog, "R2")).unwrap_err();
        assert!(
            matches!(error, PlanError::MigrationsNotOnTargetLine { ref migrations, .. } if ids(migrations) == ["x1"])
        );
    }

    #[test]
    fn cannot_go_sideways_backwards() {
        let catalog = scenario_catalog();
        let applied = AppliedMigrationSet::for_release(&catalog, release(&catalog, "R2"));
        assert!(UpgradePlan::compute(&catalog, &applied, release(&catalog, "R1p3")).is_err());
    }

    #[test]
    fn identifies_releases() {
        let catalog = scenario_catalog();
        let mut applied = AppliedMigrationSet::for_release(&catalog, release(&catalog, "R1p3"));
        assert_eq!(ReleaseMatch::identify(&catalog, &applied), ReleaseMatch::Exactly(release(&catalog, "R1p3")));
        // x1 satisfies x2, so R1p3 plus m2 is exactly the R2p1 state.
        applied.insert(MigrationId::new("m2"));
        assert_eq!(ReleaseMatch::identify(&catalog, &applied), ReleaseMatch::Exactly(release(&catalog, "R2p1")));
        // Part way from R1 to R1p2.
        let mut partial = AppliedMigrationSet::for_release(&catalog, release(&catalog, "R1"));
        partial.insert(MigrationId::new("p1"));
        partial.insert(MigrationId::new("m2"));
        assert!(matches!(
            ReleaseMatch::identify(&catalog, &partial),
            ReleaseMatch::Between { last_complete_release: Some(name), .. } if name.as_str() == "R1p1"
        ));
        applied.insert(MigrationId::new("m3"));
        assert_eq!(ReleaseMatch::identify(&catalog, &applied), ReleaseMatch::Exactly(release(&catalog, "R3")));
        assert_eq!(ReleaseMatch::identify(&catalog, &AppliedMigrationSet::default()), ReleaseMatch::Empty);
    }

    #[test]
    fn unknown_migrations_block_planning() {
        let catalog = scenario_catalog();
        let applied = AppliedMigrationSet::from_database_ids(&catalog, ["a", "from_the_future"]);
        assert!(matches!(
            UpgradePlan::compute(&catalog, &applied, release(&catalog, "R3")),
            Err(PlanError::MigrationsNotInCatalog(_))
        ));
    }

    #[test]
    fn out_of_order_state_is_rejected() {
        let catalog = scenario_catalog();
        let applied = AppliedMigrationSet::from_database_ids(&catalog, ["a", "p2"]);
        assert!(matches!(
            UpgradePlan::compute(&catalog, &applied, release(&catalog, "R3")),
            Err(PlanError::OutOfOrder { .. })
        ));
    }

    #[test]
    fn reachability_reports_routes_and_no_stranded_releases() {
        let catalog = scenario_catalog();
        let report = ReachabilityReport::compute(&catalog);
        assert!(report.stranded_releases.is_empty(), "{:?}", report.stranded_releases);
        assert!(report.route(release(&catalog, "R1p3"), release(&catalog, "R2p1")).is_some());
        assert!(report.route(release(&catalog, "R1p3"), release(&catalog, "R2")).is_none());
    }

    #[test]
    fn missing_forward_port_strands_a_release() {
        static RELEASES_WITHOUT_FORWARD_PORT: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["a"]),
            ReleaseDefinition::released("R1p1", Some("R1"), &["p1"]),
            ReleaseDefinition::released("R1p2", Some("R1p1"), &["p2"]),
            ReleaseDefinition::released("R2", Some("R1p2"), &["m2"]),
            ReleaseDefinition::released("R1p3", Some("R1p2"), &["x1"]),
            ReleaseDefinition::released("R2p1", Some("R2"), &["x2"]),
            ReleaseDefinition::released("R3", Some("R2p1"), &["m3"]),
            ReleaseDefinition::development("R3", &["dev1"]),
        ];
        let catalog = MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source_directory: "",
                migrations: MIGRATIONS,
                releases: RELEASES_WITHOUT_FORWARD_PORT,
                satisfies: &[],
            },
            migration_definitions: &[],
        })
        .unwrap();
        let report = ReachabilityReport::compute(&catalog);
        assert!(report.has_errors());
        assert_eq!(report.stranded_releases[0].release.as_str(), "R1p3");
    }
}
