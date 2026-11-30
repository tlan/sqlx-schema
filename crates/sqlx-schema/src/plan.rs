//! Upgrade planning over the release tree. Pure computation, no database.
//!
//! A database is described by the set of migrations it has applied. The plan to
//! a target release is the target's lineage minus the migrations already applied
//! or made unnecessary by an applied migration (`satisfies`), in lineage order.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;

use crate::catalog::{MigrationCatalog, ReplacedBy};
use crate::migration::MigrationId;
use crate::release::{ReleaseKind, ReleaseName};

/// The migrations a database has applied, as known to the catalog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppliedMigrationSet {
    known: BTreeSet<MigrationId>,
    /// Applied migration ids that the catalog does not contain.
    not_in_catalog: BTreeSet<String>,
    /// Of those, the ones a squash or baseline of the catalog replaced
    /// together with migrations the database never ran: id -> what
    /// replaced them.
    replaced_with_others: BTreeMap<String, ReplacedBy>,
}

impl AppliedMigrationSet {
    /// The migrations a database built exactly to `release` has applied.
    pub fn for_release(catalog: &MigrationCatalog, release: ReleaseName) -> Self {
        AppliedMigrationSet {
            known: catalog.tree().lineage(release).into_iter().collect(),
            ..AppliedMigrationSet::default()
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

    /// Note which unknown migrations a squash or baseline replaced together
    /// with migrations the database never ran (see
    /// [`MigrationCatalog::recognise`]).
    pub(crate) fn set_replaced_with_others(&mut self, replaced: BTreeMap<String, ReplacedBy>) {
        self.replaced_with_others = replaced;
    }

    /// Why this build cannot plan for the database, when it has migrations
    /// the catalog does not know: ones replaced together with migrations it
    /// never ran (it is behind: an older build must bring it up first), or
    /// others (typically a newer release ran).
    pub(crate) fn unknown_migrations_error(&self) -> Option<PlanError> {
        if self.not_in_catalog.is_empty() {
            return None;
        }
        let (replaced, other_unknown): (Vec<String>, Vec<String>) =
            self.not_in_catalog.iter().cloned().partition(|id| self.replaced_with_others.contains_key(id));
        if replaced.is_empty() {
            return Some(PlanError::MigrationsNotInCatalog {
                migrations: other_unknown,
                build_knows_none: self.known.is_empty(),
            });
        }
        let mut replaced_by = BTreeSet::new();
        let mut earlier_squashes = BTreeSet::new();
        let mut unnamed_earlier_squash = false;
        for id in &replaced {
            match self.replaced_with_others.get(id) {
                Some(ReplacedBy::Squash(migration)) => {
                    replaced_by.insert((*migration).to_owned());
                }
                Some(ReplacedBy::EarlierSquash(Some(migration))) => {
                    earlier_squashes.insert((*migration).to_owned());
                }
                Some(ReplacedBy::EarlierSquash(None)) => unnamed_earlier_squash = true,
                None => {}
            }
        }
        Some(PlanError::ReplacedWithUnrunMigrations {
            migrations: replaced,
            replaced_by: replaced_by.into_iter().collect(),
            earlier_squashes: earlier_squashes.into_iter().collect(),
            unnamed_earlier_squash,
            other_unknown,
        })
    }

    /// Record `migration` as applied (e.g. after running it).
    pub(crate) fn insert(&mut self, migration: MigrationId) {
        self.known.insert(migration);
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
        // The first in id order, as iterating `known` would give; the links
        // are few, the applied migrations many.
        catalog
            .satisfies_pairs()
            .filter(|(applied, made_unnecessary)| *made_unnecessary == migration && self.known.contains(applied))
            .map(|(applied, _)| applied)
            .min()
    }
}

/// Why no plan exists.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PlanError {
    /// The requested target release is not in the catalog.
    #[error("unknown release `{0}`")]
    UnknownRelease(String),
    /// The database has migrations this catalog does not contain: typically
    /// a newer release ran on it, and only that release (or a later one) can
    /// plan; or this build squashed or retired them without a record that
    /// tells (an older build must bring the database up first). When the
    /// build knows none of them, another migration set (such as one of
    /// sqlx-schema 0.1, whose ids 0.2 cannot use) may have made the
    /// database: `stamp` then records it as the release whose schema it has.
    #[error("{}", not_in_catalog_text(self))]
    MigrationsNotInCatalog {
        /// The applied migrations this build does not know.
        migrations: Vec<String>,
        /// Whether this build knows none of the database's migrations.
        build_knows_none: bool,
    },
    /// The database ran migrations that this build has only as part of a
    /// squashed or baseline migration that also replaced migrations the
    /// database never ran: it is behind, and an older build must bring it
    /// up first (one that has the earlier squash's result, or one from
    /// before the squash or retirement).
    #[error("{}", replaced_with_unrun_text(self))]
    ReplacedWithUnrunMigrations {
        /// What the database ran that this build has only merged with
        /// migrations it never ran.
        migrations: Vec<String>,
        /// Squashed or baseline migrations that replaced some of them
        /// together with migrations the database never ran: of this build,
        /// or earlier squashes' results this build squashed again (the
        /// database ran only part of what they replaced). A build from
        /// before them brings the database up.
        replaced_by: Vec<String>,
        /// Earlier squashes' results (not in this build) that replaced some
        /// of them, named by their records: a build that has them brings
        /// the database up.
        earlier_squashes: Vec<String>,
        /// Whether an earlier squash whose record names nothing (`hash`)
        /// replaced some of them.
        unnamed_earlier_squash: bool,
        /// The database's other migrations this build does not know at all
        /// (e.g. from a newer release or another branch).
        other_unknown: Vec<String>,
    },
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
    /// The database is past the target: it has every migration of the
    /// target (or one that stands in for it) and more. A build of a newer
    /// release should take it, or it can be downgraded.
    #[error(
        "the database is past release {target} (it has {} of later releases); use a build of a newer release, or downgrade to {target}",
        join(.migrations)
    )]
    DatabaseAhead {
        /// The requested release.
        target: ReleaseName,
        /// The applied migrations of later releases.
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
    /// A development migration that sorts before one the database already
    /// ran (a branch merged later with an earlier id) cannot run late: the
    /// later one may depend on it, or the analysis cannot tell.
    #[error(
        "the database ran development migration {applied} but not {missing}, which comes before it, and {missing} \
         cannot run after it: {reason}; revert {applied} first, or recreate the database"
    )]
    DevelopmentOutOfOrder {
        /// The applied development migration.
        applied: MigrationId,
        /// The earlier development migration that is not applied.
        missing: MigrationId,
        /// Why it cannot run late.
        reason: String,
    },
    /// A downgrade target the database is not above: it lacks migrations of
    /// the target, so getting there would mean running migrations (an
    /// upgrade, or a move to another release line).
    #[error("the database does not have migrations {} of release {target}, so it cannot be downgraded to it", join(.missing))]
    NotBelowDatabase {
        /// The requested release.
        target: ReleaseName,
        /// Migrations of the target that are neither applied nor made unnecessary.
        missing: Vec<MigrationId>,
    },
    /// A downgrade would revert `migration`, which made `needed`, a
    /// migration of the target, unnecessary: the target would lose that change.
    #[error("downgrading to {target} would revert {migration}, which release {target} needs in place of {needed}")]
    DowngradeRemovesNeededChange {
        /// The requested release.
        target: ReleaseName,
        /// The applied migration the downgrade would revert.
        migration: MigrationId,
        /// The target's migration that `migration` stands in for.
        needed: MigrationId,
    },
    /// A downgrade would revert `migration` while `later`, which completed
    /// after it, stays applied. Migrations are reverted newest first only.
    #[error(
        "downgrading to {target} would revert {migration} but keep {later}, which ran after it; migrations are reverted newest first"
    )]
    DowngradeOutOfOrder {
        /// The requested release.
        target: ReleaseName,
        /// The migration that would be reverted.
        migration: MigrationId,
        /// The migration that stays although it completed later.
        later: MigrationId,
    },
    /// A downgrade would revert migrations that have no down files.
    #[error("downgrading to {target} needs to revert {}, which cannot be reverted (no down files)", join(.migrations))]
    IrreversibleMigrations {
        /// The requested release.
        target: ReleaseName,
        /// The migrations without down files.
        migrations: Vec<MigrationId>,
    },
}

/// The message of [`PlanError::MigrationsNotInCatalog`].
fn not_in_catalog_text(error: &PlanError) -> String {
    let PlanError::MigrationsNotInCatalog { migrations, build_knows_none } = error else {
        return String::new();
    };
    let mut text = format!(
        "the database has migrations this build does not know: {}; upgrade with a newer build (or, if this build squashed or retired them, with an older one first)",
        join(migrations)
    );
    if *build_knows_none {
        text.push_str(
            "; if another migration set made it (such as one of sqlx-schema 0.1), `stamp` it as the release whose schema it has",
        );
    }
    text
}

/// The message of [`PlanError::ReplacedWithUnrunMigrations`]: which older
/// build brings the database up.
fn replaced_with_unrun_text(error: &PlanError) -> String {
    let PlanError::ReplacedWithUnrunMigrations {
        migrations,
        replaced_by,
        earlier_squashes,
        unnamed_earlier_squash,
        other_unknown,
    } = error
    else {
        return error.to_string();
    };
    let mut builds = Vec::new();
    if !earlier_squashes.is_empty() {
        builds.push(format!("one that has {}, from between that squash and the next", join(earlier_squashes)));
    }
    if *unnamed_earlier_squash {
        builds.push("one from between the squash that replaced them and the next".to_owned());
    }
    if !replaced_by.is_empty() {
        builds.push(format!("one from before {} replaced them", join(replaced_by)));
    }
    let also = if other_unknown.is_empty() {
        String::new()
    } else {
        format!(
            "; it also ran {}, which this build does not know at all, so that build must know them too",
            join(other_unknown)
        )
    };
    format!(
        "the database ran {}, which this build has only merged with migrations the database never ran; upgrade it first with an older build ({}){also}, or recreate it",
        join(migrations),
        builds.join(", or ")
    )
}

fn join<T: fmt::Display>(items: &[T]) -> String {
    items.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

/// A migration of the target that will not run because another applied migration
/// already made the same change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SkippedMigration {
    /// The target's migration that will not run.
    pub migration: MigrationId,
    /// The applied migration that already made its change (see [`crate::Satisfies`]).
    pub satisfied_by: MigrationId,
}

/// The migrations to run, in order, to bring a database to `target`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct UpgradePlan {
    /// The release the database will be at afterwards.
    pub target: ReleaseName,
    /// The migrations to run, in lineage order.
    pub migrations_to_apply: Vec<MigrationId>,
    /// Migrations of the target that will not run because an applied
    /// migration already made the same change.
    pub skipped_migrations: Vec<SkippedMigration>,
    /// Development migrations in `migrations_to_apply` that run after later
    /// development migrations the database already ran (a branch merged
    /// later with an earlier id): allowed only when none of those depends on
    /// them and the analysis sees everything both do.
    pub run_out_of_order: Vec<MigrationId>,
}

impl UpgradePlan {
    /// Compute the plan from `applied` to `target`.
    pub fn compute(
        catalog: &MigrationCatalog,
        applied: &AppliedMigrationSet,
        target: ReleaseName,
    ) -> Result<Self, PlanError> {
        if let Some(error) = applied.unknown_migrations_error() {
            return Err(error);
        }
        let lineage = catalog.tree().lineage(target);
        let in_lineage: HashSet<MigrationId> = lineage.iter().copied().collect();

        let stray: Vec<MigrationId> = applied
            .known_migrations()
            .filter(|migration| !in_lineage.contains(migration))
            .filter(|migration| {
                !catalog
                    .migrations_made_unnecessary_by(*migration)
                    .iter()
                    .any(|target_migration| in_lineage.contains(target_migration))
            })
            .collect();
        // Past the target: it has all of the target, and more.
        let has_whole_target =
            lineage.iter().all(|migration| applied.satisfying_migration(catalog, *migration).is_some());
        if !stray.is_empty() && has_whole_target {
            return Err(PlanError::DatabaseAhead { target, migrations: stray });
        }
        if !stray.is_empty() {
            return Err(PlanError::MigrationsNotOnTargetLine { target, migrations: stray });
        }

        let mut migrations_to_apply = Vec::new();
        let mut skipped_migrations = Vec::new();
        // (applied, the missing migrations before it)
        let mut applied_after_missing: Vec<(MigrationId, Vec<MigrationId>)> = Vec::new();
        for migration in &lineage {
            match applied.satisfying_migration(catalog, *migration) {
                Some(satisfied_by) if satisfied_by != *migration => {
                    skipped_migrations.push(SkippedMigration { migration: *migration, satisfied_by })
                }
                Some(_) => {
                    // Applied after an earlier lineage migration that is still missing.
                    if !migrations_to_apply.is_empty() {
                        applied_after_missing.push((*migration, migrations_to_apply.clone()));
                    }
                }
                None => migrations_to_apply.push(*migration),
            }
        }
        let run_out_of_order = Self::check_out_of_order(catalog, target, &applied_after_missing)?;
        Ok(UpgradePlan { target, migrations_to_apply, skipped_migrations, run_out_of_order })
    }

    /// The missing migrations that may run after later applied ones: only
    /// development migrations, only when the later ones do not depend on
    /// them and every statement of both was analysed. Released migrations
    /// always run strictly in order.
    fn check_out_of_order(
        catalog: &MigrationCatalog,
        target: ReleaseName,
        applied_after_missing: &[(MigrationId, Vec<MigrationId>)],
    ) -> Result<Vec<MigrationId>, PlanError> {
        if applied_after_missing.is_empty() {
            return Ok(Vec::new());
        }
        let tree = catalog.tree();
        let is_development = |migration: MigrationId| {
            tree.release(catalog.migration(migration).release).kind == ReleaseKind::Development
        };
        for (applied, missing) in applied_after_missing {
            if !std::iter::once(applied).chain(missing).all(|migration| is_development(*migration)) {
                return Err(PlanError::OutOfOrder { target, applied: *applied, missing: missing[0] });
            }
        }
        // Built only now: planning in order never needs the analysis.
        let graph = crate::dependencies::DependencyGraph::for_catalog(catalog);
        let mut run_out_of_order = Vec::new();
        for (applied, missing) in applied_after_missing {
            for missing in missing {
                let refuse =
                    |reason: String| PlanError::DevelopmentOutOfOrder { applied: *applied, missing: *missing, reason };
                for migration in [applied, missing] {
                    if !graph.is_fully_analysed(*migration) {
                        return Err(refuse(format!("the analysis cannot see everything {migration} does")));
                    }
                }
                if let Some(edge) = graph.dependencies_of(*applied).iter().find(|edge| edge.depends_on == *missing) {
                    return Err(refuse(format!("{applied} depends on it ({})", edge.reason)));
                }
                // No dependency is not enough: run in the other order, the
                // missing one could see what the applied one changed (a column
                // default, a constraint). Only migrations that share nothing
                // commute.
                let shared = graph.shared_objects(*missing, *applied);
                if !shared.is_empty() {
                    return Err(refuse(format!("both touch {}", shared.join(", "))));
                }
                if !run_out_of_order.contains(missing) {
                    run_out_of_order.push(*missing);
                }
            }
        }
        Ok(run_out_of_order)
    }

    /// Whether the database is already at the target (skipped migrations
    /// do not count).
    pub fn is_empty(&self) -> bool {
        self.migrations_to_apply.is_empty()
    }
}

impl fmt::Display for UpgradePlan {
    /// `to R3: a, b`, or `nothing to do for R3`, then one line per skipped migration.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            write!(formatter, "nothing to do for {}", self.target)?;
        } else {
            write!(formatter, "to {}: {}", self.target, join(&self.migrations_to_apply))?;
        }
        for skipped in &self.skipped_migrations {
            write!(formatter, "\nskipped: {} (already done by {})", skipped.migration, skipped.satisfied_by)?;
        }
        if !self.run_out_of_order.is_empty() {
            write!(
                formatter,
                "\nout of order: {} (after later development migrations that do not depend on it)",
                join(&self.run_out_of_order)
            )?;
        }
        Ok(())
    }
}

/// The migrations to revert, newest first, to bring a database down to an
/// earlier release.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DowngradePlan {
    /// The release the database will be at afterwards.
    pub target: ReleaseName,
    /// The migrations to revert, in the order they will be reverted (newest first).
    pub migrations_to_revert: Vec<MigrationId>,
}

impl DowngradePlan {
    /// Compute the plan from a database that has applied `completion_order`
    /// (the migrations the catalog knows, in the order they completed) down
    /// to `target`: revert every applied migration outside the target's
    /// lineage, newest first.
    ///
    /// Refuses when the database lacks migrations of the target, when a
    /// migration to revert stands in for one of the target's migrations
    /// (`satisfies`), when one to revert ran before one that stays, and when
    /// one to revert has no down files.
    pub fn compute(
        catalog: &MigrationCatalog,
        completion_order: &[MigrationId],
        target: ReleaseName,
    ) -> Result<Self, PlanError> {
        let lineage = catalog.tree().lineage(target);
        let in_lineage: HashSet<MigrationId> = lineage.iter().copied().collect();
        let mut applied = AppliedMigrationSet::default();
        for migration in completion_order {
            applied.insert(*migration);
        }

        let mut missing = Vec::new();
        for needed in &lineage {
            match applied.satisfying_migration(catalog, *needed) {
                None => missing.push(*needed),
                Some(migration) if !in_lineage.contains(&migration) => {
                    return Err(PlanError::DowngradeRemovesNeededChange { target, migration, needed: *needed });
                }
                Some(_) => {}
            }
        }
        if !missing.is_empty() {
            return Err(PlanError::NotBelowDatabase { target, missing });
        }

        let migrations_to_revert: Vec<MigrationId> =
            completion_order.iter().rev().copied().filter(|migration| !in_lineage.contains(migration)).collect();
        if let Some(oldest_reverted) = migrations_to_revert.last()
            && let Some(position) = completion_order.iter().position(|migration| migration == oldest_reverted)
            && let Some(later) = completion_order[position..].iter().find(|migration| in_lineage.contains(*migration))
        {
            return Err(PlanError::DowngradeOutOfOrder { target, migration: *oldest_reverted, later: *later });
        }

        let irreversible: Vec<MigrationId> = migrations_to_revert
            .iter()
            .copied()
            .filter(|migration| !catalog.migration(*migration).is_reversible())
            .collect();
        if !irreversible.is_empty() {
            return Err(PlanError::IrreversibleMigrations { target, migrations: irreversible });
        }
        Ok(DowngradePlan { target, migrations_to_revert })
    }

    /// Whether the database is already at the target.
    pub fn is_empty(&self) -> bool {
        self.migrations_to_revert.is_empty()
    }
}

impl fmt::Display for DowngradePlan {
    /// `down to R2: c, b`, or `nothing to do for R2`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            write!(formatter, "nothing to do for {}", self.target)
        } else {
            write!(formatter, "down to {}: {}", self.target, join(&self.migrations_to_revert))
        }
    }
}

/// The way to a release: up, or down to a release the database is past.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MigrationPlan {
    /// The migrations to run.
    Upgrade(UpgradePlan),
    /// The migrations to revert.
    Downgrade(DowngradePlan),
}

impl fmt::Display for MigrationPlan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MigrationPlan::Upgrade(plan) => plan.fmt(formatter),
            MigrationPlan::Downgrade(plan) => plan.fmt(formatter),
        }
    }
}

/// Which release a database is at.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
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
    /// Has migrations the catalog does not know (a newer release ran on it,
    /// or it is behind a squash or retirement of this build).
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
        let covered: HashSet<MigrationId> =
            last_complete_release.map(|release| tree.lineage(release).into_iter().collect()).unwrap_or_default();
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
#[non_exhaustive]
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
#[non_exhaustive]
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
#[non_exhaustive]
pub struct ReachabilityReport {
    /// Every non-empty upgrade from a released release to a release that is
    /// not its ancestor (including development).
    pub routes: Vec<Route>,
    /// Released releases from which the main head cannot be reached.
    pub stranded_releases: Vec<StrandedRelease>,
    /// The main head the stranded releases cannot reach.
    pub main_head: ReleaseName,
}

impl fmt::Display for ReachabilityReport {
    /// `possible upgrades:` with one line per route, then the stranded releases.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "possible upgrades:")?;
        for route in &self.routes {
            write!(formatter, "\n  {} -> {}: {}", route.from, route.to, join(&route.plan.migrations_to_apply))?;
        }
        for stranded in &self.stranded_releases {
            let note = if stranded.development_carries_forward_port { " (fixed in development)" } else { "" };
            write!(
                formatter,
                "\n\nstranded: {} cannot reach {}: {}{note}",
                stranded.release, self.main_head, stranded.reason
            )?;
        }
        Ok(())
    }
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
        ReachabilityReport { routes, stranded_releases, main_head: catalog.tree().main_head() }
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
                source: None,
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: SATISFIES,
                released_checksums: None,
                squashed: &[],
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

    const DOWN_SQL: &[SqlFile] = &[SqlFile { file_name: "down.pre.sql", sql: "SELECT 1;" }];

    /// The scenario's migrations with down files, except `p2`.
    fn reversible(id: &'static str) -> EmbeddedMigration {
        let down =
            if id == "p2" { DirectionFiles::EMPTY } else { DirectionFiles { pre: DOWN_SQL, post: &[], abort: None } };
        EmbeddedMigration { down, ..migration(id) }
    }

    fn reversible_catalog() -> MigrationCatalog {
        let migrations: Vec<EmbeddedMigration> = MIGRATIONS.iter().map(|migration| reversible(migration.id)).collect();
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: Box::leak(migrations.into_boxed_slice()),
                releases: RELEASES,
                satisfies: SATISFIES,
                released_checksums: None,
                squashed: &[],
            },
            migration_definitions: &[],
        })
        .expect("valid catalog")
    }

    fn order(names: &[&'static str]) -> Vec<MigrationId> {
        names.iter().map(|name| MigrationId::new(name)).collect()
    }

    #[test]
    fn downgrade_reverts_newest_first() {
        let catalog = reversible_catalog();
        let history = order(&["a", "p1", "p2", "m2", "x2", "m3", "dev1"]);
        let plan = DowngradePlan::compute(&catalog, &history, release(&catalog, "R2")).unwrap();
        assert_eq!(ids(&plan.migrations_to_revert), ["dev1", "m3", "x2"]);
        assert_eq!(plan.to_string(), "down to R2: dev1, m3, x2");
        assert!(DowngradePlan::compute(&catalog, &history, release(&catalog, "development")).unwrap().is_empty());
    }

    #[test]
    fn downgrade_refuses_what_it_cannot_undo() {
        let catalog = reversible_catalog();
        // R1p3 then R3: x1 stands in for R2p1's x2.
        let via_patch = order(&["a", "p1", "p2", "x1", "m2", "m3"]);
        let error = DowngradePlan::compute(&catalog, &via_patch, release(&catalog, "R2p1")).unwrap_err();
        assert!(matches!(error, PlanError::DowngradeRemovesNeededChange { .. }), "{error}");
        // R2 lacks x1 too, but needs no stand-in: x1 ran before m2, which stays.
        let error = DowngradePlan::compute(&catalog, &via_patch, release(&catalog, "R2")).unwrap_err();
        assert!(matches!(error, PlanError::DowngradeOutOfOrder { .. }), "{error}");

        let at_release_1_patch_1 = order(&["a", "p1"]);
        let error = DowngradePlan::compute(&catalog, &at_release_1_patch_1, release(&catalog, "R2")).unwrap_err();
        assert!(matches!(error, PlanError::NotBelowDatabase { ref missing, .. } if ids(missing) == ["p2", "m2"]));

        let at_release_1_patch_2 = order(&["a", "p1", "p2"]);
        let error = DowngradePlan::compute(&catalog, &at_release_1_patch_2, release(&catalog, "R1")).unwrap_err();
        assert!(matches!(error, PlanError::IrreversibleMigrations { ref migrations, .. } if ids(migrations) == ["p2"]));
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
    fn a_database_past_the_target_is_ahead_not_on_another_line() {
        let catalog = scenario_catalog();
        let applied = AppliedMigrationSet::for_release(&catalog, release(&catalog, "development"));
        let error = UpgradePlan::compute(&catalog, &applied, release(&catalog, "R2")).unwrap_err();
        assert!(
            matches!(error, PlanError::DatabaseAhead { ref migrations, .. } if ids(migrations) == ["dev1", "m3", "x2"]),
            "{error}"
        );
    }

    #[test]
    fn a_database_that_came_through_a_backport_is_ahead_of_that_backport() {
        let catalog = scenario_catalog();
        // R1p3, then up to R3 (x1 stands in for x2).
        let applied = AppliedMigrationSet::from_database_ids(&catalog, ["a", "p1", "p2", "x1", "m2", "m3"]);
        let error = UpgradePlan::compute(&catalog, &applied, release(&catalog, "R1p3")).unwrap_err();
        assert!(
            matches!(error, PlanError::DatabaseAhead { ref migrations, .. } if ids(migrations) == ["m2", "m3"]),
            "{error}"
        );
        // A database at R1p3 lacks R2's m2: R2 is another line, not behind it.
        let at_patch = AppliedMigrationSet::for_release(&catalog, release(&catalog, "R1p3"));
        let error = UpgradePlan::compute(&catalog, &at_patch, release(&catalog, "R2")).unwrap_err();
        assert!(matches!(error, PlanError::MigrationsNotOnTargetLine { .. }), "{error}");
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
            Err(PlanError::MigrationsNotInCatalog { build_knows_none: false, .. })
        ));
    }

    #[test]
    fn a_database_whose_migrations_the_build_knows_none_of_is_also_told_about_stamp() {
        let catalog = scenario_catalog();
        let foreign = AppliedMigrationSet::from_database_ids(&catalog, ["r1_0001_create_person"]);
        let error = foreign.unknown_migrations_error().unwrap();
        assert!(matches!(error, PlanError::MigrationsNotInCatalog { build_knows_none: true, .. }));
        assert!(error.to_string().ends_with(
            "with an older one first); if another migration set made it (such as one of sqlx-schema 0.1), `stamp` it as the release whose schema it has"
        ));

        let newer = AppliedMigrationSet::from_database_ids(&catalog, ["a", "from_the_future"]);
        let error = newer.unknown_migrations_error().unwrap();
        assert!(matches!(error, PlanError::MigrationsNotInCatalog { build_knows_none: false, .. }));
        assert!(!error.to_string().contains("stamp"), "{error}");
    }

    #[test]
    fn migrations_replaced_with_unrun_ones_say_which_older_build_and_keep_the_other_unknown_ones() {
        let catalog = scenario_catalog();
        let mut applied = AppliedMigrationSet::from_database_ids(&catalog, ["a", "g", "h", "i", "from_a_branch"]);
        applied.set_replaced_with_others(BTreeMap::from([
            ("g".to_owned(), ReplacedBy::EarlierSquash(Some("s1"))),
            ("h".to_owned(), ReplacedBy::EarlierSquash(Some("s1"))),
            ("i".to_owned(), ReplacedBy::Squash("m2")),
        ]));
        let error = UpgradePlan::compute(&catalog, &applied, release(&catalog, "R3")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the database ran g, h, i, which this build has only merged with migrations the database never ran; \
             upgrade it first with an older build (one that has s1, from between that squash and the next, \
             or one from before m2 replaced them); it also ran from_a_branch, which this build does not know at \
             all, so that build must know them too, or recreate it"
        );
        let PlanError::ReplacedWithUnrunMigrations { other_unknown, .. } = error else { panic!("{error:?}") };
        assert_eq!(other_unknown, ["from_a_branch"]);

        // A `hash` record names no earlier squash.
        applied.set_replaced_with_others(BTreeMap::from([("g".to_owned(), ReplacedBy::EarlierSquash(None))]));
        let error = UpgradePlan::compute(&catalog, &applied, release(&catalog, "R3")).unwrap_err().to_string();
        assert!(
            error.contains("ran g, which")
                && error.contains("(one from between the squash that replaced them and the next)")
        );
        assert!(error.contains("it also ran from_a_branch, h, i,"), "{error}");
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
                source: None,
                migrations: MIGRATIONS,
                releases: RELEASES_WITHOUT_FORWARD_PORT,
                satisfies: &[],
                released_checksums: None,
                squashed: &[],
            },
            migration_definitions: &[],
        })
        .unwrap();
        let report = ReachabilityReport::compute(&catalog);
        assert!(report.has_errors());
        assert_eq!(report.stranded_releases[0].release.as_str(), "R1p3");
    }

    /// R1 (base) and development d1 (table a), d2 (table b), d3 (a column of
    /// a), d4 (a row of base), d5 (a default of base).
    fn development_catalog() -> MigrationCatalog {
        const fn with_sql(id: &'static str, sql: &'static [SqlFile]) -> EmbeddedMigration {
            EmbeddedMigration {
                id,
                up: DirectionFiles { pre: sql, post: &[], abort: None },
                down: DirectionFiles::EMPTY,
                depends_on: &[],
                copy_of: None,
            }
        }
        static MIGRATIONS: &[EmbeddedMigration] = &[
            with_sql("base", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE base (x int);" }]),
            with_sql("d1", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE a (x int);" }]),
            with_sql("d2", &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE b (y int);" }]),
            with_sql("d3", &[SqlFile { file_name: "up.pre.sql", sql: "ALTER TABLE a ADD COLUMN z int;" }]),
            with_sql("d4", &[SqlFile { file_name: "up.pre.sql", sql: "INSERT INTO base DEFAULT VALUES;" }]),
            with_sql(
                "d5",
                &[SqlFile { file_name: "up.pre.sql", sql: "ALTER TABLE base ALTER COLUMN x SET DEFAULT 5;" }],
            ),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["base"]),
            ReleaseDefinition::development("R1", &["d1", "d2", "d3", "d4", "d5"]),
        ];
        MigrationCatalog::build(CatalogDefinition {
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
        .unwrap()
    }

    #[cfg(feature = "sql-analysis")]
    #[test]
    fn an_independent_development_migration_runs_after_later_ones() {
        let catalog = development_catalog();
        let development = catalog.tree().development();
        // A branch adding d1 was merged after a database ran d2.
        let applied = AppliedMigrationSet::from_database_ids(&catalog, ["base", "d2"]);
        let plan = UpgradePlan::compute(&catalog, &applied, development).unwrap();
        assert_eq!(ids(&plan.migrations_to_apply), ["d1", "d3", "d4", "d5"]);
        assert_eq!(ids(&plan.run_out_of_order), ["d1"]);
        assert!(
            plan.to_string()
                .ends_with("\nout of order: d1 (after later development migrations that do not depend on it)")
        );

        // d3 changes the table d1 creates: d1 cannot come after it.
        let applied = AppliedMigrationSet::from_database_ids(&catalog, ["base", "d2", "d3"]);
        let error = UpgradePlan::compute(&catalog, &applied, development).unwrap_err();
        assert!(
            matches!(&error, PlanError::DevelopmentOutOfOrder { applied, missing, .. }
                if applied.as_str() == "d3" && missing.as_str() == "d1"),
            "{error}"
        );
        assert!(error.to_string().contains("d3 depends on it"), "{error}");

        // d5 does not depend on d4, but d4's row would get d5's default if it ran later.
        let applied = AppliedMigrationSet::from_database_ids(&catalog, ["base", "d1", "d2", "d3", "d5"]);
        let error = UpgradePlan::compute(&catalog, &applied, development).unwrap_err();
        assert!(
            matches!(&error, PlanError::DevelopmentOutOfOrder { applied, missing, .. }
                if applied.as_str() == "d5" && missing.as_str() == "d4"),
            "{error}"
        );
        assert!(error.to_string().contains("both touch"), "{error}");
    }

    #[cfg(not(feature = "sql-analysis"))]
    #[test]
    fn without_the_analysis_development_migrations_never_run_out_of_order() {
        let catalog = development_catalog();
        let applied = AppliedMigrationSet::from_database_ids(&catalog, ["base", "d2"]);
        let error = UpgradePlan::compute(&catalog, &applied, catalog.tree().development()).unwrap_err();
        assert!(matches!(error, PlanError::DevelopmentOutOfOrder { .. }), "{error}");
    }
}
