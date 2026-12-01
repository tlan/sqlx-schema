//! The catalog: every migration, the release tree and the `satisfies` links,
//! validated together.

use std::collections::{HashMap, HashSet};
use std::fmt;

use sqlx_schema_layout::{MigrationsLayout, NamingScheme, Problems};

use crate::migration::{Direction, EmbeddedMigration, ExecutionMode, Migration, MigrationDefinition, MigrationId};
use crate::release::{
    ReleaseDefinition, ReleaseKind, ReleaseName, ReleaseTree, ReleasedChecksum, ReplacedSet, Satisfies, Squashed,
};

/// A migration set as embedded by
/// [`embed_migrations!`](crate::embed_migrations): the SQL of every
/// migration and the release tree from the settings file.
#[derive(Clone, Copy, Debug)]
pub struct EmbeddedMigrations {
    /// Where the files were when the crate was built: the default place for
    /// proposals and release cuts. `None` for catalogs built by hand.
    pub source: Option<EmbeddedSource>,
    /// Every migration directory.
    pub migrations: &'static [EmbeddedMigration],
    /// In release order; exactly one development release.
    pub releases: &'static [ReleaseDefinition],
    /// Pairs of migrations that make the same change on two release lines.
    pub satisfies: &'static [Satisfies],
    /// The checksums the settings file records for released migrations.
    /// `embed_migrations!` always gives `Some`: then every released
    /// migration must have one, and must still match it, or the catalog is
    /// invalid, so a build whose released migrations were edited refuses to
    /// run. `None` (catalogs built by hand, e.g. in tests) checks nothing.
    pub released_checksums: Option<&'static [ReleasedChecksum]>,
    /// What squashed and baseline migrations replaced (the settings file's
    /// `[squashed]`), so databases that ran the replaced ones are recognised.
    pub squashed: &'static [Squashed],
}

/// Where an embedded migration set's files were when the crate was built, as
/// [`embed_migrations!`](crate::embed_migrations) found them.
#[derive(Clone, Copy, Debug)]
pub struct EmbeddedSource {
    /// The crate's directory (absolute).
    pub crate_directory: &'static str,
    /// The settings file, relative to the crate directory (`/` separators).
    pub settings_file: &'static str,
    /// The migrations folder, relative to the crate directory (`/` separators).
    pub migrations_directory: &'static str,
    /// Folder of the released migrations, inside the migrations folder.
    pub released_folder: &'static str,
    /// Folder of the development migrations, inside the migrations folder.
    pub development_folder: &'static str,
    /// How migration ids start.
    pub naming: NamingScheme,
}

impl EmbeddedSource {
    /// The layout these files had, in `crate_directory` (normally
    /// [`EmbeddedSource::crate_directory`]; another one for a copy of the crate).
    pub fn layout_in(&self, crate_directory: &std::path::Path) -> MigrationsLayout {
        let relative = |path: &str| path.split('/').collect::<std::path::PathBuf>();
        MigrationsLayout {
            crate_directory: crate_directory.to_owned(),
            settings_file: relative(self.settings_file),
            migrations_directory: relative(self.migrations_directory),
            released_directory: self.released_folder.to_owned(),
            development_directory: self.development_folder.to_owned(),
            naming: self.naming,
        }
    }

    /// The layout these files had when the crate was built.
    pub fn layout(&self) -> MigrationsLayout {
        self.layout_in(std::path::Path::new(self.crate_directory))
    }
}

/// Everything an application declares about its migrations.
#[derive(Clone, Copy, Debug)]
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
    pub problems: Problems,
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
    /// Where the files were when the application was built.
    source: Option<EmbeddedSource>,
    /// Whether the released migrations were checked against recorded checksums.
    checksums_recorded: bool,
    /// What squashed migrations replaced, including records that outlived
    /// their migration (squashed again).
    squashed: Vec<Squashed>,
}

/// Squashed migrations a database's unknown migrations stand for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Recognition {
    /// Each recognised squashed migration with the ids it replaced.
    pub(crate) squashes: Vec<(MigrationId, Vec<String>)>,
    /// Unknown ids a record replaced but no migration of the catalog stands
    /// for, because a squash or baseline merged them with migrations the
    /// database never ran: id -> what replaced them.
    pub(crate) replaced_with_others: std::collections::BTreeMap<String, ReplacedBy>,
}

/// What replaced migrations a database ran, together with migrations it
/// never ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReplacedBy {
    /// A squashed or baseline migration that also replaced migrations the
    /// database never ran: one of this build, or an earlier squash's result
    /// this build squashed again (the database ran only part of what that
    /// squash replaced). A build from before it brings the database up.
    Squash(&'static str),
    /// An earlier squash's result, which this build merged further with
    /// migrations the database never ran: a build that has it (one from
    /// between the two squashes) brings the database up. Its name, unless
    /// its record is a `hash` one, keyed by a token.
    EarlierSquash(Option<&'static str>),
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
        builder.check_released_checksums();
        builder.check_squashed();
        builder.finish()
    }

    /// Where the migration set's files were when the application was built;
    /// `None` for catalogs not built from `embed_migrations!`.
    pub fn source(&self) -> Option<&EmbeddedSource> {
        self.source.as_ref()
    }

    /// How the migration set's ids start (sequence for catalogs built by hand).
    pub fn naming(&self) -> NamingScheme {
        self.source.map(|source| source.naming).unwrap_or_default()
    }

    /// Whether the catalog was built with the checksums the settings file
    /// records (always, from `embed_migrations!`), which then all match.
    pub(crate) fn checksums_recorded(&self) -> bool {
        self.checksums_recorded
    }

    /// The squashed migrations that the unknown applied migrations of a
    /// database (id → checksum as hex) stand for.
    ///
    /// The squash history is replayed on them: a named record whose
    /// migrations are all there turns them into its migration; a set whose
    /// fingerprint is a `hash` record's turns into the migrations of that
    /// squash. Repeated until nothing changes, so a database that ran the
    /// originals of a squash whose result a later squash replaced is followed
    /// through both. What ends as a migration of the catalog is recognised,
    /// with the database's ids it stands for.
    pub(crate) fn recognise(&self, unknown: &std::collections::BTreeMap<String, String>) -> Recognition {
        let mut items: Vec<ReplayItem> = unknown
            .iter()
            .map(|(id, checksum)| ReplayItem {
                token: crate::migration::migration_token(id, checksum),
                ids: vec![id.clone()],
                record: None,
            })
            .collect();
        let outputs: Vec<String> = self.squashed.iter().map(|record| self.output_token(record)).collect();
        let mut applied = vec![false; self.squashed.len()];
        loop {
            let mut progressed = false;
            for (index, record) in self.squashed.iter().enumerate() {
                let ReplacedSet::Migrations(entries) = record.replaced else { continue };
                if applied[index] || entries.is_empty() {
                    continue;
                }
                let tokens: Vec<String> = entries
                    .iter()
                    .map(|entry| crate::migration::migration_token(entry.migration, entry.checksum))
                    .collect();
                if !tokens.iter().all(|token| items.iter().any(|item| item.token == *token)) {
                    continue;
                }
                let ids = take_items(&mut items, |item| tokens.contains(&item.token));
                items.push(ReplayItem { token: outputs[index].clone(), ids, record: Some(index) });
                applied[index] = true;
                progressed = true;
            }
            if let Some((hash, chosen)) = self.find_hash_group(&items, &applied) {
                let ids = take_items(&mut items, |item| chosen.contains(&item.token));
                // The merged migrations of one squash share its fingerprint.
                for (index, record) in self.squashed.iter().enumerate() {
                    if !applied[index] && matches!(record.replaced, ReplacedSet::Hash(other) if other == hash) {
                        items.push(ReplayItem { token: outputs[index].clone(), ids: ids.clone(), record: Some(index) });
                        applied[index] = true;
                    }
                }
                progressed = true;
            }
            if !progressed {
                break;
            }
        }
        let replaced_with_others = self.replaced_with_others(&items);
        let mut recognised: Vec<(usize, MigrationId, Vec<String>)> = items
            .into_iter()
            .filter_map(|item| {
                let index = item.record?;
                let migration = self.find_migration(self.squashed[index].migration)?.id;
                Some((index, migration, item.ids))
            })
            .collect();
        recognised.sort_by_key(|(index, _, _)| *index);
        Recognition {
            squashes: recognised.into_iter().map(|(_, migration, ids)| (migration, ids)).collect(),
            replaced_with_others,
        }
    }

    /// What the replay left that a record replaced: a record's result the
    /// catalog no longer has (squashed again with migrations the database
    /// never ran), or a migration a named record lists among others the
    /// database did not run (a squash or baseline it only partly ran).
    fn replaced_with_others(&self, items: &[ReplayItem]) -> std::collections::BTreeMap<String, ReplacedBy> {
        let mut replaced = std::collections::BTreeMap::new();
        for item in items {
            let replaced_by = match item.record {
                Some(index) if self.find_migration(self.squashed[index].migration).is_none() => {
                    let record = &self.squashed[index];
                    // A `hash` record that outlived its migration is keyed by a token, not a name.
                    ReplacedBy::EarlierSquash(record.checksum.is_some().then_some(record.migration))
                }
                Some(_) => continue,
                None => {
                    let named_in = |record: &&Squashed| match record.replaced {
                        ReplacedSet::Migrations(entries) => entries.iter().any(|entry| {
                            crate::migration::migration_token(entry.migration, entry.checksum) == item.token
                        }),
                        ReplacedSet::Hash(_) => false,
                    };
                    // Of this build, or one that outlived its migration (which
                    // the replay did not apply: the database ran only part of it).
                    let Some(record) = self.squashed.iter().find(named_in) else { continue };
                    ReplacedBy::Squash(record.migration)
                }
            };
            for id in &item.ids {
                replaced.insert(id.clone(), replaced_by.clone());
            }
        }
        replaced
    }

    /// The token of what `record` turns its migrations into: its migration
    /// as the catalog has it, or, for a record that outlived its migration,
    /// that migration as it was.
    fn output_token(&self, record: &Squashed) -> String {
        match (self.find_migration(record.migration), record.checksum) {
            (Some(migration), _) => crate::migration::migration_token(record.migration, &migration.checksum.to_hex()),
            (None, Some(checksum)) => crate::migration::migration_token(record.migration, checksum),
            // A `hash` record that outlived its migration is keyed by its token.
            (None, None) => record.migration.to_owned(),
        }
    }

    /// A set among `items` whose fingerprint is that of a `hash` record not
    /// yet applied: (that fingerprint, the set's tokens). Only migrations a
    /// squash may have replaced take part: what the database ran that the
    /// catalog does not know, and what records produced that the catalog no
    /// longer has (a migration of the catalog was never replaced). All of
    /// them first; then, for up to [`MAX_MIGRATIONS_TO_SPLIT`], every subset.
    fn find_hash_group(&self, items: &[ReplayItem], applied: &[bool]) -> Option<(&'static str, Vec<String>)> {
        use sha2::{Digest, Sha256};

        let hashes: Vec<&'static str> = self
            .squashed
            .iter()
            .zip(applied)
            .filter_map(|(record, applied)| match record.replaced {
                ReplacedSet::Hash(hash) if !applied => Some(hash),
                _ => None,
            })
            .collect();
        let mut candidates: Vec<&str> = items
            .iter()
            .filter(|item| {
                item.record.is_none_or(|index| self.find_migration(self.squashed[index].migration).is_none())
            })
            .map(|item| item.token.as_str())
            .collect();
        if hashes.is_empty() || candidates.is_empty() {
            return None;
        }
        // Sorted once: every subset is then sorted too, as the fingerprint
        // needs, and is hashed without collecting it.
        candidates.sort_unstable();
        let matching = |chosen: &dyn Fn(usize) -> bool| -> Option<&'static str> {
            let mut hasher = Sha256::new();
            for (index, token) in candidates.iter().enumerate() {
                if chosen(index) {
                    hasher.update(token.as_bytes());
                }
            }
            let fingerprint: String = hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
            hashes.iter().find(|hash| **hash == fingerprint).copied()
        };
        let tokens = |chosen: &dyn Fn(usize) -> bool| -> Vec<String> {
            candidates
                .iter()
                .enumerate()
                .filter(|(index, _)| chosen(*index))
                .map(|(_, token)| (*token).to_owned())
                .collect()
        };
        if let Some(hash) = matching(&|_| true) {
            return Some((hash, tokens(&|_| true)));
        }
        if candidates.len() > MAX_MIGRATIONS_TO_SPLIT {
            return None;
        }
        (1..(1_u32 << candidates.len()) - 1).find_map(|choice| {
            let chosen = move |index: usize| choice & (1 << index) != 0;
            matching(&chosen).map(|hash| (hash, tokens(&chosen)))
        })
    }

    /// Every record of `[squashed]`: what each squashed or baseline
    /// migration replaced, and the records that outlived their migration.
    pub fn squash_records(&self) -> impl Iterator<Item = Squashed> + '_ {
        self.squashed.iter().copied()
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
        self.index_by_id.get(id).map(|index| &self.migrations[*index])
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

/// Above this many unknown migrations left after the named records, only
/// their whole set is compared with the `hash` records: splitting it tries
/// every subset.
const MAX_MIGRATIONS_TO_SPLIT: usize = 16;

/// A migration while the squash history is replayed: its token, the
/// database's migrations it stands for, and the record that produced it.
struct ReplayItem {
    token: String,
    ids: Vec<String>,
    record: Option<usize>,
}

/// Remove the items `take` selects; the database ids they stand for, sorted.
fn take_items(items: &mut Vec<ReplayItem>, take: impl Fn(&ReplayItem) -> bool) -> Vec<String> {
    let mut ids = Vec::new();
    items.retain(|item| {
        if take(item) {
            ids.extend(item.ids.iter().cloned());
            false
        } else {
            true
        }
    });
    // A squash with several migrations gives each all of its ids; a later
    // squash of two of them takes them once.
    ids.sort();
    ids.dedup();
    ids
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
    /// A backport copy (in `[copies]` of the settings file, written by
    /// `release accept`) is the same change as its original, so when the application
    /// gives it no definition of its own it runs the same way and with the same
    /// code, also when the original is itself a copy (a backport of a
    /// backport). Only that explicit marker counts: two hand-written
    /// migrations linked by `[satisfies]` may be written differently for
    /// their lines.
    fn definition_for(&self, files: &'static EmbeddedMigration) -> MigrationDefinition {
        let mut current = files;
        // Bounded, so a cycle of copies ends (in the defaults).
        for _ in 0..=self.embedded_by_id.len() {
            if let Some(definition) = self.definitions_by_id.get(current.id) {
                return MigrationDefinition { id: files.id, ..*definition };
            }
            match current.copy_of.and_then(|original| self.embedded_by_id.get(original)) {
                Some(original) => current = original,
                None => break,
            }
        }
        MigrationDefinition::defaults(files.id)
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
                // A release's migration is always in its lineage.
                let Some(position) = lineage.iter().position(|id| id == migration_id) else { continue };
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

    /// Every released migration still has the checksum the settings file
    /// recorded for it, and only released migrations have one.
    fn check_released_checksums(&mut self) {
        let Some(recorded) = self.definition.embedded.released_checksums else { return };
        let mut by_migration = HashMap::new();
        for entry in recorded {
            match self.index_by_id.get(&MigrationId::new(entry.migration)) {
                Some(&index) if self.tree.release(self.migrations[index].release).kind == ReleaseKind::Released => {
                    by_migration.insert(entry.migration, entry.checksum);
                }
                Some(_) => self.problems.push(format!(
                    "the settings file records a checksum for `{}`, which is not released yet; remove it",
                    entry.migration
                )),
                None => self.problems.push(format!(
                    "the settings file records a checksum for `{}`, which is not a migration of any release; \
                     remove it",
                    entry.migration
                )),
            }
        }
        let mut missing: Vec<(ReleaseName, String)> = Vec::new();
        for migration in &self.migrations {
            if self.tree.release(migration.release).kind != ReleaseKind::Released {
                continue;
            }
            let actual = migration.checksum.to_hex();
            match by_migration.get(migration.id.as_str()) {
                Some(recorded) if **recorded == actual => {}
                Some(recorded) => self.problems.push(format!(
                    "released migration `{}` changed after its release (the settings file records checksum \
                     {recorded}, its files and definition now give {actual}); restore it and make the change in a \
                     new migration",
                    migration.id
                )),
                None => missing.push((migration.release, format!("      {} = \"{actual}\"", migration.id))),
            }
        }
        if !missing.is_empty() {
            let mut lines = Vec::new();
            for release in self.tree.releases() {
                let entries: Vec<&str> =
                    missing.iter().filter(|(of, _)| *of == release.name).map(|(_, line)| line.as_str()).collect();
                if !entries.is_empty() {
                    lines.push(format!("      [releases.{}.checksums]", toml_key(release.name.as_str())));
                    lines.extend(entries.into_iter().map(str::to_owned));
                }
            }
            self.problems.push(format!(
                "{} released migration(s) have no recorded checksum; if their files are as released, add these \
                 lines to the settings file:\n{}",
                missing.len(),
                lines.join("\n")
            ));
        }
    }

    /// Every squash record names a migration of the catalog, or outlived
    /// its migration: then it has that migration's checksum (named) or is
    /// keyed by its token (`hash`).
    fn check_squashed(&mut self) {
        for squashed in self.definition.embedded.squashed {
            let exists = self.index_by_id.contains_key(&MigrationId::new(squashed.migration));
            let is_token = squashed.migration.len() == 64
                && squashed.migration.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
            let outlived = match squashed.replaced {
                ReplacedSet::Migrations(_) => squashed.checksum.is_some(),
                ReplacedSet::Hash(_) => is_token,
            };
            if exists && squashed.checksum.is_some() {
                self.problems.push(format!(
                    "[squashed] `{}` has a `checksum`, which only a record whose migration is gone has",
                    squashed.migration
                ));
            } else if !exists && !outlived {
                self.problems.push(format!(
                    "[squashed] records what `{}` replaced, but there is no such migration",
                    squashed.migration
                ));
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
        let squashed = self.definition.embedded.squashed.to_vec();
        let catalog = MigrationCatalog {
            migrations: self.migrations,
            index_by_id: self.index_by_id,
            tree: self.tree,
            satisfies,
            source: self.definition.embedded.source,
            checksums_recorded: self.definition.embedded.released_checksums.is_some(),
            squashed,
        };
        self.problems.into_result(catalog, |problems| CatalogError { problems })
    }
}

/// `name` as a TOML key: bare when it can be, quoted otherwise (`"1.4.0"`).
fn toml_key(name: &str) -> String {
    if !name.is_empty() && name.chars().all(|character| character.is_ascii_alphanumeric() || "_-".contains(character)) {
        name.to_owned()
    } else {
        format!("{name:?}")
    }
}

/// Problems with a single migration's configuration.
fn configuration_problems(migration: &Migration) -> Problems {
    let mut problems = Problems::new();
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
        // Statements PostgreSQL refuses in a transaction run alone, outside
        // one; an abort file runs in the abort's transaction.
        for file in files.pre.iter().chain(files.post) {
            if let Err(problem) = crate::sql_text::outside_transaction(file.sql) {
                problems.push(format!("migration `{id}` {}: {problem}", file.file_name));
            }
        }
        // A plain REINDEX alone may run there too (not of a partitioned
        // relation on PostgreSQL 14+, which fails cleanly).
        if let Some(file) = &files.abort
            && !matches!(
                crate::sql_text::outside_transaction(file.sql),
                Ok(None | Some(crate::sql_text::OutsideTransaction::Reindex { concurrently: false, .. }))
            )
        {
            problems.push(format!(
                "migration `{id}` {}: an abort file runs in a transaction, so it cannot hold a statement \
                 PostgreSQL refuses in one (e.g. CREATE INDEX CONCURRENTLY)",
                file.file_name
            ));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration::{DeclaredDependency, DirectionFiles, SqlFile};
    use crate::release::ReleasedChecksum;

    const SQL: &[SqlFile] = &[SqlFile { file_name: "up.pre.sql", sql: "SELECT 1;" }];

    #[test]
    fn statements_outside_a_transaction_must_be_alone_named_and_not_in_abort_files() {
        static FILES: &[SqlFile] = &[
            SqlFile { file_name: "up.pre.sql", sql: "CREATE INDEX CONCURRENTLY a ON t (x); SELECT 1;" },
            SqlFile { file_name: "up.pre.2.sql", sql: "CREATE INDEX CONCURRENTLY ON t (x);" },
            SqlFile { file_name: "up.pre.3.sql", sql: "CREATE INDEX CONCURRENTLY b ON t (y);" },
        ];
        static MIGRATION: EmbeddedMigration = EmbeddedMigration {
            id: "m",
            up: DirectionFiles {
                pre: FILES,
                post: &[],
                abort: Some(SqlFile { file_name: "up.abort.sql", sql: "DROP INDEX CONCURRENTLY b;" }),
            },
            down: DirectionFiles::EMPTY,
            depends_on: &[],
            copy_of: None,
        };
        let definition = MigrationDefinition {
            up: ExecutionMode::Phased { resumable: true, abortable: true },
            ..MigrationDefinition::defaults("m")
        };
        let migration = Migration::new(&MIGRATION, definition, ReleaseName::new("R1"));
        let problems = configuration_problems(&migration).to_string();
        assert!(problems.contains("up.pre.sql: a statement that cannot run in a transaction"), "{problems}");
        assert!(problems.contains("up.pre.2.sql: CREATE INDEX CONCURRENTLY needs an index name"), "{problems}");
        assert!(!problems.contains("up.pre.3.sql"), "{problems}");
        assert!(problems.contains("up.abort.sql: an abort file runs in a transaction"), "{problems}");
    }

    #[test]
    fn a_plain_reindex_alone_may_be_an_abort_file() {
        static MIGRATION: EmbeddedMigration = EmbeddedMigration {
            id: "m",
            up: DirectionFiles {
                pre: SQL,
                post: &[],
                abort: Some(SqlFile { file_name: "up.abort.sql", sql: "REINDEX TABLE t;" }),
            },
            down: DirectionFiles::EMPTY,
            depends_on: &[],
            copy_of: None,
        };
        let definition = MigrationDefinition {
            up: ExecutionMode::Phased { resumable: true, abortable: true },
            ..MigrationDefinition::defaults("m")
        };
        let migration = Migration::new(&MIGRATION, definition, ReleaseName::new("R1"));
        let problems = configuration_problems(&migration).to_string();
        assert!(problems.is_empty(), "{problems}");
    }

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
            embedded: EmbeddedMigrations {
                source: None,
                migrations,
                releases: RELEASES,
                satisfies: &[],
                released_checksums: None,
                squashed: &[],
            },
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
                source: None,
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: SATISFIES,
                released_checksums: None,
                squashed: &[],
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

    /// The example tree with `checksums` recorded; `b` has other SQL than `a`.
    fn build_with_checksums(checksums: Option<&'static [ReleasedChecksum]>) -> Result<MigrationCatalog, CatalogError> {
        static OTHER_SQL: &[SqlFile] = &[SqlFile { file_name: "up.pre.sql", sql: "SELECT 2;" }];
        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration("a", &[]),
            EmbeddedMigration { up: DirectionFiles { pre: OTHER_SQL, post: &[], abort: None }, ..migration("b", &[]) },
            migration("fix", &[]),
            migration("c", &[]),
            migration("d", &[]),
            migration("e", &[]),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["a", "b"]),
            ReleaseDefinition::released("R1p1", Some("R1"), &["fix"]),
            ReleaseDefinition::released("R2", Some("R1"), &["c", "d"]),
            ReleaseDefinition::development("R2", &["e"]),
        ];
        MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: &[],
                released_checksums: checksums,
                squashed: &[],
            },
            migration_definitions: &[],
        })
    }

    /// Recorded checksums: the actual ones of `migrations`, with `changes`
    /// (migration, checksum) applied.
    fn recorded(migrations: &[&'static str], changes: &[(&'static str, &'static str)]) -> &'static [ReleasedChecksum] {
        let actual = build_with_checksums(None).unwrap();
        let entries: Vec<ReleasedChecksum> = migrations
            .iter()
            .map(|&migration| ReleasedChecksum {
                migration,
                checksum: Box::leak(actual.find_migration(migration).unwrap().checksum.to_hex().into_boxed_str()),
            })
            .chain(changes.iter().map(|&(migration, checksum)| ReleasedChecksum { migration, checksum }))
            .collect();
        Box::leak(entries.into_boxed_slice())
    }

    #[test]
    fn matching_checksums_build_and_development_migrations_need_none() {
        build_with_checksums(Some(recorded(&["a", "b", "fix", "c", "d"], &[]))).unwrap();
    }

    #[test]
    fn a_released_migration_that_no_longer_matches_its_recorded_checksum_is_refused() {
        let edited = "0".repeat(64);
        let edited: &'static str = Box::leak(edited.into_boxed_str());
        // b's files changed since it was recorded; d has no checksum; e is
        // not released; nothing is called `gone`.
        let checksums = recorded(&["a", "fix", "c"], &[("b", edited), ("e", edited), ("gone", edited)]);
        let problems = build_with_checksums(Some(checksums)).unwrap_err().problems.join("\n");
        let actual = build_with_checksums(None).unwrap();
        let checksum_of = |id: &str| actual.find_migration(id).unwrap().checksum.to_hex();
        for expected in [
            format!(
                "released migration `b` changed after its release (the settings file records checksum {edited}, \
                 its files and definition now give {}); restore it and make the change in a new migration",
                checksum_of("b")
            ),
            format!(
                "1 released migration(s) have no recorded checksum; if their files are as released, add these \
                     lines to the settings file:\n      [releases.{}.checksums]\n      d = \"{}\"",
                actual.migration(MigrationId::new("d")).release,
                checksum_of("d")
            ),
            "the settings file records a checksum for `e`, which is not released yet".to_owned(),
            "the settings file records a checksum for `gone`, which is not a migration of any release".to_owned(),
        ] {
            assert!(problems.contains(&expected), "{expected:?} not in:\n{problems}");
        }
        assert_eq!(problems.matches("released migration `").count(), 1, "only b changed:\n{problems}");
    }

    #[test]
    fn a_backport_of_a_backport_runs_like_the_first_original() {
        use crate::migration::ExecutionMode;
        static MIGRATIONS: &[EmbeddedMigration] = &[
            EmbeddedMigration { copy_of: Some("fix"), ..migration("a", &[]) },
            migration("b", &[]),
            EmbeddedMigration { copy_of: Some("d"), ..migration("fix", &[]) },
            migration("c", &[]),
            migration("d", &[]),
            migration("e", &[]),
        ];
        static DEFINITIONS: &[MigrationDefinition] = &[MigrationDefinition {
            up: ExecutionMode::Phased { resumable: true, abortable: false },
            ..MigrationDefinition::defaults("d")
        }];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["a", "b"]),
            ReleaseDefinition::released("R1p1", Some("R1"), &["fix"]),
            ReleaseDefinition::released("R2", Some("R1"), &["c", "d"]),
            ReleaseDefinition::development("R2", &["e"]),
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
            migration_definitions: DEFINITIONS,
        })
        .unwrap();
        let copy_of_copy = catalog.find_migration("a").unwrap();
        assert_eq!(copy_of_copy.definition.id, "a");
        assert_eq!(copy_of_copy.definition.up, ExecutionMode::Phased { resumable: true, abortable: false });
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

    #[test]
    fn unknown_migrations_are_recognised_by_ids_or_by_fingerprints() {
        use std::collections::BTreeMap;

        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration("base", &[]),
            migration("one", &[]),
            migration("two", &[]),
            migration("three", &[]),
            migration("four", &[]),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["base"]),
            ReleaseDefinition::development("R1", &["one", "two", "three", "four"]),
        ];
        let checksum = |digit: char| -> &'static str {
            Box::leak(std::iter::repeat_n(digit, 64).collect::<String>().into_boxed_str())
        };
        let hash = |pairs: &[(&str, &'static str)]| -> &'static str {
            Box::leak(crate::migration::fingerprint(pairs.iter().copied()).into_boxed_str())
        };
        let squashed: &'static [Squashed] = Box::leak(Box::new([
            // `one` replaced a and b, named.
            Squashed {
                migration: "one",
                replaced: ReplacedSet::Migrations(Box::leak(Box::new([
                    ReleasedChecksum { migration: "a", checksum: checksum('a') },
                    ReleasedChecksum { migration: "b", checksum: checksum('b') },
                ]))),
                squash: None,
                checksum: None,
            },
            // `two` and `three` came from one squash of c and d, fingerprinted.
            Squashed {
                migration: "two",
                replaced: ReplacedSet::Hash(hash(&[("c", checksum('c')), ("d", checksum('d'))])),
                squash: None,
                checksum: None,
            },
            Squashed {
                migration: "three",
                replaced: ReplacedSet::Hash(hash(&[("d", checksum('d')), ("c", checksum('c'))])),
                squash: None,
                checksum: None,
            },
            // `four` came from another squash, of e and f, fingerprinted.
            Squashed {
                migration: "four",
                replaced: ReplacedSet::Hash(hash(&[("e", checksum('e')), ("f", checksum('f'))])),
                squash: None,
                checksum: None,
            },
        ]));
        let catalog = MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: &[],
                released_checksums: None,
                squashed,
            },
            migration_definitions: &[],
        })
        .unwrap();
        let unknown = |pairs: &[(&str, char)]| -> BTreeMap<String, String> {
            pairs.iter().map(|(id, digit)| ((*id).to_owned(), checksum(*digit).to_owned())).collect()
        };
        let recognised = |pairs: &[(&str, char)]| -> Vec<&str> {
            catalog.recognise(&unknown(pairs)).squashes.iter().map(|(migration, _)| migration.as_str()).collect()
        };

        assert_eq!(recognised(&[("a", 'a'), ("b", 'b'), ("c", 'c'), ("d", 'd')]), ["one", "two", "three"]);
        assert_eq!(recognised(&[("a", 'a'), ("b", 'b')]), ["one"]);
        assert!(recognised(&[("a", 'a'), ("b", 'x')]).is_empty(), "an edited replaced migration is not recognised");
        assert!(recognised(&[("a", 'a')]).is_empty(), "a part of the set is not recognised");
        // e belongs to no squash: it stays unknown (and the runner refuses it).
        assert_eq!(recognised(&[("c", 'c'), ("d", 'd'), ("e", 'e')]), ["two", "three"]);
        assert!(recognised(&[("c", 'c'), ("e", 'e')]).is_empty(), "the fingerprint covers exactly the set");
        // A database that ran what two fingerprinted squashes replaced.
        assert_eq!(recognised(&[("c", 'c'), ("d", 'd'), ("e", 'e'), ("f", 'f')]), ["two", "three", "four"]);
        let groups = catalog.recognise(&unknown(&[("c", 'c'), ("e", 'e'), ("d", 'd'), ("f", 'f')])).squashes;
        assert_eq!(groups[2].1, ["e", "f"]);
        assert_eq!(recognised(&[("c", 'c'), ("d", 'd'), ("e", 'e'), ("f", 'f'), ("g", 'g')]), ["two", "three", "four"]);
    }

    #[test]
    fn records_that_outlived_their_migration_are_followed_through_later_squashes() {
        use std::collections::BTreeMap;

        static MIGRATIONS: &[EmbeddedMigration] =
            &[migration("base", &[]), migration("five", &[]), migration("six", &[])];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["base"]),
            ReleaseDefinition::development("R1", &["five", "six"]),
        ];
        let checksum = |digit: char| -> &'static str {
            Box::leak(std::iter::repeat_n(digit, 64).collect::<String>().into_boxed_str())
        };
        let leak = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
        let entries = |pairs: &[(&'static str, char)]| -> &'static [ReleasedChecksum] {
            Box::leak(
                pairs
                    .iter()
                    .map(|(migration, digit)| ReleasedChecksum { migration, checksum: checksum(*digit) })
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            )
        };
        let squashed: &'static [Squashed] = Box::leak(Box::new([
            // Named: g and h were squashed into s1, then s1 and i into five.
            Squashed {
                migration: "s1",
                replaced: ReplacedSet::Migrations(entries(&[("g", 'g'), ("h", 'h')])),
                squash: None,
                checksum: Some(checksum('1')),
            },
            Squashed {
                migration: "five",
                replaced: ReplacedSet::Migrations(entries(&[("s1", '1'), ("i", 'i')])),
                squash: None,
                checksum: None,
            },
            // Hash: j and k were squashed into s2, then s2 and l into six;
            // s2's record is keyed by its token and names nothing.
            Squashed {
                migration: leak(crate::migration::migration_token("s2", checksum('2'))),
                replaced: ReplacedSet::Hash(leak(crate::migration::fingerprint([
                    ("j", checksum('j')),
                    ("k", checksum('k')),
                ]))),
                squash: None,
                checksum: None,
            },
            Squashed {
                migration: "six",
                replaced: ReplacedSet::Hash(leak(crate::migration::fingerprint([
                    ("s2", checksum('2')),
                    ("l", checksum('l')),
                ]))),
                squash: None,
                checksum: None,
            },
        ]));
        let catalog = MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: &[],
                released_checksums: None,
                squashed,
            },
            migration_definitions: &[],
        })
        .unwrap();
        let recognised = |pairs: &[(&str, char)]| -> Vec<(String, Vec<String>)> {
            let unknown: BTreeMap<String, String> =
                pairs.iter().map(|(id, digit)| ((*id).to_owned(), checksum(*digit).to_owned())).collect();
            catalog
                .recognise(&unknown)
                .squashes
                .into_iter()
                .map(|(migration, ids)| (migration.as_str().to_owned(), ids))
                .collect()
        };
        let strings = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();

        // Skipped the build between the squashes: the originals.
        assert_eq!(recognised(&[("g", 'g'), ("h", 'h'), ("i", 'i')]), [("five".to_owned(), strings(&["g", "h", "i"]))]);
        assert_eq!(recognised(&[("j", 'j'), ("k", 'k'), ("l", 'l')]), [("six".to_owned(), strings(&["j", "k", "l"]))]);
        // Upgraded in between: the first squash's result.
        assert_eq!(recognised(&[("s1", '1'), ("i", 'i')]), [("five".to_owned(), strings(&["i", "s1"]))]);
        assert_eq!(recognised(&[("s2", '2'), ("l", 'l')]), [("six".to_owned(), strings(&["l", "s2"]))]);
        // Both at once.
        let both = recognised(&[("g", 'g'), ("h", 'h'), ("i", 'i'), ("j", 'j'), ("k", 'k'), ("l", 'l')]);
        assert_eq!(both.iter().map(|(migration, _)| migration.as_str()).collect::<Vec<_>>(), ["five", "six"]);
        // Half of the history is not enough.
        assert!(recognised(&[("g", 'g'), ("h", 'h')]).is_empty());
        assert!(recognised(&[("j", 'j'), ("k", 'k')]).is_empty());

        // ... but it tells what replaced what the database ran: an earlier
        // squash's result (by name when the record names it), or a squash
        // (of this build, or an earlier one) that the database only partly ran.
        let replaced = |pairs: &[(&str, char)]| -> Vec<(String, ReplacedBy)> {
            let unknown: BTreeMap<String, String> =
                pairs.iter().map(|(id, digit)| ((*id).to_owned(), checksum(*digit).to_owned())).collect();
            catalog.recognise(&unknown).replaced_with_others.into_iter().collect()
        };
        let earlier = ReplacedBy::EarlierSquash;
        assert_eq!(
            replaced(&[("g", 'g'), ("h", 'h'), ("x", 'x')]),
            [("g".to_owned(), earlier(Some("s1"))), ("h".to_owned(), earlier(Some("s1")))]
        );
        assert_eq!(
            replaced(&[("j", 'j'), ("k", 'k')]),
            [("j".to_owned(), earlier(None)), ("k".to_owned(), earlier(None))]
        );
        assert_eq!(replaced(&[("i", 'i')]), [("i".to_owned(), ReplacedBy::Squash("five"))]);
        // Only part of what the earlier squash replaced: a build from before it.
        assert_eq!(replaced(&[("g", 'g')]), [("g".to_owned(), ReplacedBy::Squash("s1"))]);
        assert_eq!(
            replaced(&[("g", 'g'), ("i", 'i')]),
            [("g".to_owned(), ReplacedBy::Squash("s1")), ("i".to_owned(), ReplacedBy::Squash("five"))]
        );
        // Recognised, or unknown to every record: nothing.
        assert!(replaced(&[("g", 'g'), ("h", 'h'), ("i", 'i')]).is_empty());
        assert!(replaced(&[("x", 'x')]).is_empty());
    }

    #[test]
    fn a_record_without_its_migration_must_say_it_outlived_it() {
        static MIGRATIONS: &[EmbeddedMigration] = &[migration("base", &[])];
        static RELEASES: &[ReleaseDefinition] =
            &[ReleaseDefinition::released("R1", None, &["base"]), ReleaseDefinition::development("R1", &[])];
        static SQUASHED: &[Squashed] = &[
            Squashed { migration: "gone", replaced: ReplacedSet::Migrations(&[]), squash: None, checksum: None },
            Squashed {
                migration: "base",
                replaced: ReplacedSet::Migrations(&[]),
                squash: None,
                checksum: Some("1111111111111111111111111111111111111111111111111111111111111111"),
            },
        ];
        let problems = MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: &[],
                released_checksums: None,
                squashed: SQUASHED,
            },
            migration_definitions: &[],
        })
        .unwrap_err()
        .problems
        .join("\n");
        assert!(problems.contains("records what `gone` replaced, but there is no such migration"), "{problems}");
        assert!(problems.contains("`base` has a `checksum`"), "{problems}");
    }

    #[test]
    fn hash_records_ignore_what_named_records_turned_into_catalog_migrations_and_ids_are_not_repeated() {
        use std::collections::BTreeMap;

        static MIGRATIONS: &[EmbeddedMigration] =
            &[migration("baseline", &[]), migration("kept", &[]), migration("merged", &[])];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["baseline", "kept"]),
            ReleaseDefinition::development("R1", &["merged"]),
        ];
        let checksum = |digit: char| -> &'static str {
            Box::leak(std::iter::repeat_n(digit, 64).collect::<String>().into_boxed_str())
        };
        let leak = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
        // A retired lineage of 20 migrations (more than a split tries).
        let lineage: Vec<(String, &'static str)> =
            (0..20).map(|number| (format!("l{number:02}"), checksum('1'))).collect();
        let baseline_hash = leak(crate::migration::fingerprint(lineage.iter().map(|(id, sum)| (id.as_str(), *sum))));
        let two = leak(crate::migration::migration_token("two", checksum('2')));
        let three = leak(crate::migration::migration_token("three", checksum('3')));
        let squash_one = leak(crate::migration::fingerprint([("c", checksum('c')), ("d", checksum('d'))]));
        let squashed: &'static [Squashed] = Box::leak(Box::new([
            Squashed {
                migration: "baseline",
                replaced: ReplacedSet::Hash(baseline_hash),
                squash: None,
                checksum: None,
            },
            // A retired side line's fix stands for the kept forward-port.
            Squashed {
                migration: "kept",
                replaced: ReplacedSet::Migrations(Box::leak(Box::new([ReleasedChecksum {
                    migration: "x",
                    checksum: checksum('x'),
                }]))),
                squash: None,
                checksum: None,
            },
            // c and d were squashed into two and three (hash), which were squashed into merged.
            Squashed { migration: two, replaced: ReplacedSet::Hash(squash_one), squash: None, checksum: None },
            Squashed { migration: three, replaced: ReplacedSet::Hash(squash_one), squash: None, checksum: None },
            Squashed {
                migration: "merged",
                replaced: ReplacedSet::Migrations(Box::leak(Box::new([
                    ReleasedChecksum { migration: "two", checksum: checksum('2') },
                    ReleasedChecksum { migration: "three", checksum: checksum('3') },
                ]))),
                squash: None,
                checksum: None,
            },
        ]));
        let catalog = MigrationCatalog::build(CatalogDefinition {
            embedded: EmbeddedMigrations {
                source: None,
                migrations: MIGRATIONS,
                releases: RELEASES,
                satisfies: &[],
                released_checksums: None,
                squashed,
            },
            migration_definitions: &[],
        })
        .unwrap();

        let mut unknown: BTreeMap<String, String> =
            lineage.iter().map(|(id, sum)| (id.clone(), (*sum).to_owned())).collect();
        unknown.insert("x".to_owned(), checksum('x').to_owned());
        let recognised: Vec<String> =
            catalog.recognise(&unknown).squashes.iter().map(|(migration, _)| migration.as_str().to_owned()).collect();
        assert_eq!(recognised, ["baseline", "kept"]);

        let unknown: BTreeMap<String, String> = [("c", 'c'), ("d", 'd')]
            .iter()
            .map(|(id, digit)| ((*id).to_owned(), checksum(*digit).to_owned()))
            .collect();
        let squashes = catalog.recognise(&unknown).squashes;
        assert_eq!(squashes.len(), 1);
        assert_eq!(squashes[0].1, ["c", "d"], "each replaced migration once");
    }
}
