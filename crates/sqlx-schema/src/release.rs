//! The release tree: every release has a parent and adds a few migrations.
//!
//! ```text
//! R1 ── R1p1 ── R1p2 ─┬── R1p3
//!                     └── R2 ── R2p1 ── R3 ── development
//! ```
//!
//! The migrations of a release are its *lineage*: the migrations of every release on
//! the path from the root, in order. `development` is the unreleased work on
//! the current branch; its parent is the newest release of that branch (the
//! *main head*).

use std::collections::HashMap;
use std::fmt;

use sqlx_schema_layout::Problems;

use crate::migration::MigrationId;
use crate::schema::{DatabaseSchema, SchemaFileError, SchemaFormat};

/// Name of the release that holds unreleased migrations.
pub const DEVELOPMENT_RELEASE: &str = "development";

/// Name of a release, e.g. `R2p1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReleaseName(&'static str);

impl ReleaseName {
    /// Wrap a name. Nothing is validated here; the catalog checks that
    /// every name it is given belongs to a declared release.
    pub const fn new(name: &'static str) -> Self {
        ReleaseName(name)
    }

    /// The name as text.
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for ReleaseName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

/// A shipped release, or the unreleased development work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseKind {
    /// Shipped to databases; its migrations must never change again.
    Released,
    /// The unreleased work ([`DEVELOPMENT_RELEASE`]); its migrations may
    /// still be edited, merged or squashed.
    Development,
}

/// A release as the application declares it. Declare releases in the
/// order they were released.
#[derive(Clone, Copy, Debug)]
pub struct ReleaseDefinition {
    /// Unique release name, e.g. `R2p1`.
    pub name: &'static str,
    /// The release this one builds on; `None` only for the single root release.
    pub parent: Option<&'static str>,
    /// Whether the release is shipped or the development work.
    pub kind: ReleaseKind,
    /// Migrations this release adds, in the order they run.
    pub migrations: &'static [&'static str],
    /// Its expected schema, written when it was cut; `None` for
    /// development and for releases cut before sqlx-schema 0.3.
    pub expected_schema: Option<ExpectedSchema>,
}

/// A release's expected schema as embedded by
/// [`catalog!`](crate::catalog): the text of its `schema.json` or
/// `schema.yaml` (and of `schema.sql`, the same schema rendered for review).
#[derive(Clone, Copy, Debug)]
pub struct ExpectedSchema {
    /// JSON or YAML.
    pub format: SchemaFormat,
    /// The file's text.
    pub text: &'static str,
    /// The text of `schema.sql`, when the release has one.
    pub sql: Option<&'static str>,
}

impl ExpectedSchema {
    /// The schema the file describes.
    pub fn read(&self) -> Result<DatabaseSchema, SchemaFileError> {
        DatabaseSchema::from_text(self.format, self.text)
    }
}

impl ReleaseDefinition {
    /// The release with its expected schema.
    pub const fn with_expected_schema(mut self, schema: ExpectedSchema) -> Self {
        self.expected_schema = Some(schema);
        self
    }

    /// A shipped release.
    pub const fn released(
        name: &'static str,
        parent: Option<&'static str>,
        migrations: &'static [&'static str],
    ) -> Self {
        ReleaseDefinition { name, parent, kind: ReleaseKind::Released, migrations, expected_schema: None }
    }

    /// The unreleased work on top of `parent` (exactly one per catalog).
    pub const fn development(parent: &'static str, migrations: &'static [&'static str]) -> Self {
        ReleaseDefinition {
            name: DEVELOPMENT_RELEASE,
            parent: Some(parent),
            kind: ReleaseKind::Development,
            migrations,
            expected_schema: None,
        }
    }

    /// The unreleased work of a project that has no release yet: the only
    /// release of its catalog, building on an empty database.
    pub const fn first_development(migrations: &'static [&'static str]) -> Self {
        ReleaseDefinition {
            name: DEVELOPMENT_RELEASE,
            parent: None,
            kind: ReleaseKind::Development,
            migrations,
            expected_schema: None,
        }
    }
}

/// Declares that once `applied_migration` has run, `makes_unnecessary` must not
/// run: they are the same change written for two release lines, typically
/// a backported fix and its original.
#[derive(Clone, Copy, Debug)]
pub struct Satisfies {
    /// The migration whose being applied makes the other one unnecessary.
    pub applied_migration: &'static str,
    /// The migration that is then skipped by every upgrade.
    pub makes_unnecessary: &'static str,
}

/// The checksum recorded for a released migration in the settings file
/// (`[releases.<release>.checksums]`) when its release was cut (64 lowercase hex digits, as
/// [`MigrationChecksum::to_hex`](crate::MigrationChecksum::to_hex) gives it).
#[derive(Clone, Copy, Debug)]
pub struct ReleasedChecksum {
    /// The released migration.
    pub migration: &'static str,
    /// Its checksum when it was released.
    pub checksum: &'static str,
}

/// What a squashed (or baseline) migration replaced, from the settings
/// file's `[squashed]`: a database that ran exactly the replaced migrations,
/// in those versions, is treated as having run `migration`.
///
/// A record outlives its migration when a later squash replaces that
/// migration too: it stays, so a database that ran the first squash's
/// originals is followed through both squashes. It then has `checksum`
/// (named records), or `migration` is the migration's
/// [`migration_token`](crate::migration_token) (`hash` records, which name
/// nothing).
#[derive(Clone, Copy, Debug)]
pub struct Squashed {
    /// The migration that replaced others (or, for a `hash` record that
    /// outlived its migration, that migration's token).
    pub migration: &'static str,
    /// What it replaced.
    pub replaced: ReplacedSet,
    /// For a named record: the fingerprint of everything its squash
    /// replaced (a `hash` record's value is that fingerprint).
    pub squash: Option<&'static str>,
    /// For a named record that outlived its migration: that migration's checksum.
    pub checksum: Option<&'static str>,
}

/// The migrations a [`Squashed`] migration replaced.
#[derive(Clone, Copy, Debug)]
pub enum ReplacedSet {
    /// Their [`fingerprint`](crate::migration::fingerprint): reveals nothing
    /// about them. Matches only when they are all the database's unknown
    /// migrations.
    Hash(&'static str),
    /// Each of them with its checksum.
    Migrations(&'static [ReleasedChecksum]),
}

/// A release in the resolved tree.
#[derive(Clone, Debug)]
pub struct Release {
    /// The release's name.
    pub name: ReleaseName,
    /// Whether it is shipped or the development work.
    pub kind: ReleaseKind,
    /// The release it builds on; `None` for the root.
    pub parent: Option<ReleaseName>,
    /// Releases that build on this one, in declaration order.
    pub children: Vec<ReleaseName>,
    /// Migrations this release adds.
    pub migrations: Vec<MigrationId>,
    /// Position in the declaration list (release order).
    pub declaration_order: usize,
    /// Its expected schema, if it has one.
    pub expected_schema: Option<ExpectedSchema>,
}

/// The validated release tree. Built by [`crate::MigrationCatalog`].
#[derive(Clone, Debug)]
pub struct ReleaseTree {
    releases: Vec<Release>,
    index_by_name: HashMap<ReleaseName, usize>,
    root: ReleaseName,
    development: ReleaseName,
}

impl ReleaseTree {
    /// Build the tree, collecting every structural problem.
    pub(crate) fn build(definitions: &[ReleaseDefinition]) -> Result<Self, Problems> {
        let mut builder = ReleaseTreeBuilder::default();
        builder.declare(definitions);
        let root = builder.single("root release (without parent)", |release| release.parent.is_none());
        let development = builder.single("development release", |release| release.kind == ReleaseKind::Development);
        builder.link_children();
        builder.check_development();
        builder.check_parent_cycles();
        let ReleaseTreeBuilder { releases, index_by_name, problems } = builder;
        match (root, development) {
            (Some(root), Some(development)) if problems.is_empty() => {
                Ok(ReleaseTree { releases, index_by_name, root, development })
            }
            _ => Err(problems),
        }
    }

    /// The release named `name`.
    ///
    /// # Panics
    ///
    /// If no release of that name is in the tree; use [`ReleaseTree::find`]
    /// for names that come from outside the catalog.
    pub fn release(&self, name: ReleaseName) -> &Release {
        &self.releases[self.index_by_name[&name]]
    }

    /// Look up a release by its text name.
    pub fn find(&self, name: &str) -> Option<&Release> {
        self.releases.iter().find(|release| release.name.as_str() == name)
    }

    /// All releases in declaration order.
    pub fn releases(&self) -> &[Release] {
        &self.releases
    }

    /// The first release, the only one without a parent.
    pub fn root(&self) -> ReleaseName {
        self.root
    }

    /// The development release (named [`DEVELOPMENT_RELEASE`]).
    pub fn development(&self) -> ReleaseName {
        self.development
    }

    /// The newest release of this branch: the parent of `development`, or
    /// development itself before the first release.
    pub fn main_head(&self) -> ReleaseName {
        self.release(self.development).parent.unwrap_or(self.development)
    }

    /// Whether a release has been cut (development builds on one).
    pub fn has_releases(&self) -> bool {
        self.release(self.development).parent.is_some()
    }

    /// Releases from the root down to `name`, inclusive.
    pub fn path_from_root(&self, name: ReleaseName) -> Vec<ReleaseName> {
        let mut path = vec![name];
        let mut current = self.release(name).parent;
        while let Some(parent) = current {
            path.push(parent);
            current = self.release(parent).parent;
        }
        path.reverse();
        path
    }

    /// The migrations of every release from the root down to `name`, in order.
    pub fn lineage(&self, name: ReleaseName) -> Vec<MigrationId> {
        self.path_from_root(name).into_iter().flat_map(|release| self.release(release).migrations.clone()).collect()
    }

    /// True when `ancestor` is on the path from the root to `descendant`
    /// (a release counts as its own ancestor).
    pub fn is_ancestor(&self, ancestor: ReleaseName, descendant: ReleaseName) -> bool {
        self.path_from_root(descendant).contains(&ancestor)
    }

    /// The deepest release that is an ancestor of both.
    pub fn lowest_common_ancestor(&self, first: ReleaseName, second: ReleaseName) -> ReleaseName {
        let second_path = self.path_from_root(second);
        self.path_from_root(first)
            .into_iter()
            .rev()
            .find(|release| second_path.contains(release))
            // Every release descends from the root.
            .unwrap_or(self.root)
    }

    /// Releases ordered so every parent comes before its children.
    pub fn parents_first(&self) -> Vec<ReleaseName> {
        let mut ordered = Vec::with_capacity(self.releases.len());
        let mut pending = vec![self.root];
        while let Some(name) = pending.pop() {
            ordered.push(name);
            let mut children = self.release(name).children.clone();
            children.sort_by_key(|child| std::cmp::Reverse(self.release(*child).declaration_order));
            pending.extend(children);
        }
        ordered
    }
}

/// Builds a [`ReleaseTree`] step by step, collecting every structural problem.
#[derive(Default)]
struct ReleaseTreeBuilder {
    releases: Vec<Release>,
    index_by_name: HashMap<ReleaseName, usize>,
    problems: Problems,
}

impl ReleaseTreeBuilder {
    /// Every declared release, in declaration order; a name declared twice
    /// keeps its first declaration.
    fn declare(&mut self, definitions: &[ReleaseDefinition]) {
        for (order, definition) in definitions.iter().enumerate() {
            let name = ReleaseName::new(definition.name);
            if self.index_by_name.contains_key(&name) {
                self.problems.push(format!("release `{name}` is declared twice"));
                continue;
            }
            self.index_by_name.insert(name, self.releases.len());
            self.releases.push(Release {
                name,
                kind: definition.kind,
                parent: definition.parent.map(ReleaseName::new),
                children: Vec::new(),
                migrations: definition.migrations.iter().map(|id| MigrationId::new(id)).collect(),
                declaration_order: order,
                expected_schema: definition.expected_schema,
            });
        }
    }

    /// The one release matching `is_it`, or `None` (and a problem) when
    /// there is not exactly one, e.g. one root release.
    fn single(&mut self, what: &str, is_it: impl Fn(&Release) -> bool) -> Option<ReleaseName> {
        let found: Vec<ReleaseName> =
            self.releases.iter().filter(|release| is_it(release)).map(|release| release.name).collect();
        if found.len() == 1 {
            return Some(found[0]);
        }
        self.problems.push(format!("there must be exactly one {what}, found {}", found.len()));
        None
    }

    fn link_children(&mut self) {
        let mut children: Vec<(usize, ReleaseName)> = Vec::new();
        for release in &self.releases {
            if let Some(parent) = release.parent {
                match self.index_by_name.get(&parent) {
                    Some(&parent_index) => children.push((parent_index, release.name)),
                    None => self.problems.push(format!("release `{}` has unknown parent `{parent}`", release.name)),
                }
            }
        }
        for (parent_index, child) in children {
            self.releases[parent_index].children.push(child);
        }
    }

    /// Development is a leaf on top of a released release.
    fn check_development(&mut self) {
        for release in &self.releases {
            if release.kind != ReleaseKind::Development {
                continue;
            }
            if !release.children.is_empty() {
                self.problems.push("the development release cannot have child releases");
            }
            if let Some(parent) = release.parent.and_then(|parent| self.index_by_name.get(&parent))
                && self.releases[*parent].kind == ReleaseKind::Development
            {
                self.problems.push("the development release must build on a released release");
            }
        }
    }

    /// Every release must reach the root without revisiting a release.
    fn check_parent_cycles(&mut self) {
        for release in &self.releases {
            let mut seen = vec![release.name];
            let mut current = release.parent;
            while let Some(parent) = current {
                if seen.contains(&parent) {
                    self.problems.push(format!("release `{}` is part of a parent cycle", release.name));
                    break;
                }
                seen.push(parent);
                current = self.index_by_name.get(&parent).and_then(|index| self.releases[*index].parent);
            }
        }
    }
}

impl fmt::Display for ReleaseTree {
    /// `releases (main head: R3):`, then one line per release: its parent
    /// and migrations.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "releases (main head: {}):", self.main_head())?;
        for release in self.releases() {
            let kind = if release.kind == ReleaseKind::Development { " (unreleased)" } else { "" };
            let parent = release.parent.map_or_else(|| "-".to_owned(), |parent| parent.to_string());
            let migrations: Vec<&str> = release.migrations.iter().map(|migration| migration.as_str()).collect();
            write!(formatter, "\n  {}{kind}  parent {parent}  migrations: {}", release.name, migrations.join(", "))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_declared_twice_is_a_problem_not_a_panic() {
        // The duplicate used to overwrite the first release's index with one
        // past the end, and the parent wiring then indexed out of bounds.
        let definitions = [
            ReleaseDefinition::released("R1", None, &[]),
            ReleaseDefinition::released("R2", Some("R1"), &[]),
            ReleaseDefinition::released("R1", None, &[]),
            ReleaseDefinition::development("R2", &[]),
        ];
        let problems = ReleaseTree::build(&definitions).unwrap_err();
        assert!(problems.iter().any(|problem| problem.contains("`R1` is declared twice")), "{problems:?}");
    }
}
