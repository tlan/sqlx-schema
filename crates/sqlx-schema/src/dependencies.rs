//! The dependency graph between migrations, and the closure of a selection.
//!
//! The order of migrations (ids, release order) does not say what a
//! migration needs: migration 5 may need none of 1-4, or only one of them.
//! Edges come from two sources:
//!
//! * declared in the settings file's `[dependencies]` (for dependencies the SQL
//!   does not show, such as Rust code reading what another migration wrote);
//! * detected from the SQL text (objects a migration uses or changes that an
//!   earlier migration created or changed) by PostgreSQL's parser (`pg_query`, the `sql-analysis` feature);
//!   [`DependencyGraph::for_catalog`] adds them.
//!
//! Selecting migrations for a release takes the [closure](DependencyGraph::closure):
//! the selection plus everything it needs that the target does not have yet.
//! No database is involved.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::catalog::MigrationCatalog;
use crate::migration::{Direction, MigrationId};
pub use crate::sql_analysis::UnanalysedStatement;
use crate::sql_analysis::{
    ANALYSIS_AVAILABLE, Change, Definition, MigrationAnalysis, QualifiedName, SqlObject, analyse_migration,
    infer_dependencies_from,
};

/// Why [`DependencyGraph::for_catalog`] assumes dependencies in a build
/// without the `sql-analysis` feature.
pub const ASSUMED_WITHOUT_ANALYSIS: &str = "SQL not analysed (built without the sql-analysis feature)";

/// The file name [`DependencyGraph::unanalysed`] reports a migration's Rust code under.
pub const RUST_CODE: &str = "Rust code";

/// Why one migration depends on another.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DependencyReason {
    /// Declared in the settings file's `[dependencies]`, with its reason.
    Declared(String),
    /// Found in the SQL: the database objects both migrations touch, e.g.
    /// `column public.person.phone`.
    Detected(Vec<String>),
    /// Not known, so assumed to be safe: the SQL was not analysed, and why.
    Assumed(String),
}

impl fmt::Display for DependencyReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DependencyReason::Declared(reason) => write!(formatter, "declared: {reason}"),
            DependencyReason::Detected(objects) => write!(formatter, "uses {}", objects.join(", ")),
            DependencyReason::Assumed(why) => write!(formatter, "assumed: {why}"),
        }
    }
}

/// `migration` needs `depends_on` to have run first.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DependencyEdge {
    /// The dependent migration.
    pub migration: MigrationId,
    /// The migration it needs.
    pub depends_on: MigrationId,
    /// Why.
    pub reason: DependencyReason,
}

/// A migration the closure of a selection contains.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClosureMember {
    /// The migration.
    pub migration: MigrationId,
    /// True when it was selected, false when a selected (or pulled-in)
    /// migration needs it.
    pub selected: bool,
    /// The edges that pulled it in (empty for a selected migration that
    /// nothing else in the closure needs).
    pub needed_by: Vec<DependencyEdge>,
}

/// Every dependency edge between the migrations of a catalog.
#[derive(Clone, Debug, Default)]
pub struct DependencyGraph {
    /// migration -> the edges to what it needs, in insertion order.
    edges: BTreeMap<MigrationId, Vec<DependencyEdge>>,
    /// The SQL analysis of each migration, when built by [`DependencyGraph::for_catalog`].
    analyses: BTreeMap<MigrationId, MigrationAnalysis>,
}

impl DependencyGraph {
    /// The full graph of a catalog: the declared dependencies plus those
    /// detected in the SQL.
    ///
    /// Each migration's up SQL (pre files, then post files) is analysed once.
    /// Dependencies are inferred along every release line, that is the
    /// lineage of every release without children (development included), so
    /// a migration is compared with everything that runs before it on any
    /// line it belongs to. Nothing needs a database.
    ///
    /// Built without the `sql-analysis` feature, every migration instead
    /// depends on every earlier migration of its lineage
    /// ([`DependencyReason::Assumed`]), so a [closure](DependencyGraph::closure)
    /// can never select too little.
    pub fn for_catalog(catalog: &MigrationCatalog) -> Self {
        let mut graph = DependencyGraph::declared(catalog);
        for migration in catalog.migrations() {
            let files = migration.direction_files(Direction::Up);
            let sql: Vec<(&str, &str)> =
                files.pre.iter().chain(files.post).map(|file| (file.file_name, file.sql)).collect();
            let mut analysis = analyse_migration(&sql);
            if migration.has_code() {
                analysis.unanalysed.push(UnanalysedStatement {
                    file_name: RUST_CODE.to_owned(),
                    line: 0,
                    reason: "not analysed; declare what it needs in the settings file".to_owned(),
                });
            }
            graph.analyses.insert(migration.id, analysis);
        }
        // What runs before a migration is the same on every line through its
        // release (the ancestors' lineage, then the release's earlier
        // migrations), so each release's migrations are compared once.
        let tree = catalog.tree();
        for release in tree.releases() {
            let lineage = tree.lineage(release.name);
            let first_own = lineage.len() - release.migrations.len();
            if !ANALYSIS_AVAILABLE {
                // Nothing can be detected, so nothing may be assumed
                // independent: each migration needs everything before it.
                for (index, migration) in lineage.iter().enumerate().skip(first_own) {
                    for earlier in &lineage[..index] {
                        graph.add(DependencyEdge {
                            migration: *migration,
                            depends_on: *earlier,
                            reason: DependencyReason::Assumed(ASSUMED_WITHOUT_ANALYSIS.to_owned()),
                        });
                    }
                }
                continue;
            }
            let ordered: Vec<(&str, &MigrationAnalysis)> = lineage
                .iter()
                .filter_map(|migration| graph.analyses.get(migration).map(|analysis| (migration.as_str(), analysis)))
                .collect();
            // Every migration has an analysis; counted anyway, so the index
            // stays right if one had none.
            let own_analysed =
                release.migrations.iter().filter(|migration| graph.analyses.contains_key(*migration)).count();
            let detected = infer_dependencies_from(&ordered, ordered.len() - own_analysed);
            for dependency in detected {
                let id = |text: &str| catalog.find_migration(text).map(|migration| migration.id);
                if let (Some(migration), Some(depends_on)) = (id(&dependency.migration), id(&dependency.depends_on)) {
                    let objects = dependency.because.iter().map(ToString::to_string).collect();
                    graph.add_detected(migration, depends_on, objects);
                }
            }
        }
        graph
    }

    /// The SQL analysis of `migration`; `None` unless the graph was built by
    /// [`DependencyGraph::for_catalog`].
    pub(crate) fn analysis(&self, migration: MigrationId) -> Option<&MigrationAnalysis> {
        self.analyses.get(&migration)
    }

    /// Whether every statement of `migration` was analysed (so its detected
    /// dependencies are complete); false when it was not analysed at all.
    pub fn is_fully_analysed(&self, migration: MigrationId) -> bool {
        self.analysis(migration).is_some_and(MigrationAnalysis::is_complete)
    }

    /// Every statement the analysis could not account for, by migration (in
    /// id order), including each migration's Rust code (file name
    /// [`RUST_CODE`], line 0). Dependencies hidden in these must be declared
    /// by hand.
    pub fn unanalysed(&self) -> impl Iterator<Item = (MigrationId, &UnanalysedStatement)> {
        self.analyses
            .iter()
            .flat_map(|(migration, analysis)| analysis.unanalysed.iter().map(move |statement| (*migration, statement)))
    }

    /// The database objects `migration` defines or uses, rendered (e.g.
    /// `column person.phone`), sorted; empty without an analysis.
    pub fn touched_objects(&self, migration: MigrationId) -> Vec<String> {
        let objects: BTreeSet<String> = touched(self.analysis(migration)).map(ToString::to_string).collect();
        objects.into_iter().collect()
    }

    /// The tables and columns `migration` uses that neither it nor any
    /// earlier migration of its release line creates, rendered (e.g.
    /// `table audit_log`), sorted; a missing table is listed once, without
    /// its columns. They must exist in the target databases
    /// some other way (created outside the migrations, or by an extension).
    /// Empty when the migration was not analysed.
    ///
    /// Names match the way inferred dependencies match them: an unqualified
    /// name matches any schema. A column counts as created when its table was
    /// created without listing columns (`CREATE TABLE ... AS`, a view, `LIKE`)
    /// or inherits it. Types, functions and the like are not reported; the
    /// server and extensions provide them legitimately.
    pub fn undefined_uses(&self, catalog: &MigrationCatalog, migration: MigrationId) -> Vec<String> {
        let Some(analysis) = self.analysis(migration) else { return Vec::new() };
        let lineage = catalog.tree().lineage(catalog.migration(migration).release);
        let up_to = lineage.iter().position(|id| *id == migration).map_or(lineage.len(), |position| position + 1);
        let line_analyses: Vec<&MigrationAnalysis> =
            lineage[..up_to].iter().filter_map(|id| self.analysis(*id)).collect();
        let line = LineDefinitions::new(&line_analyses);
        let missing: Vec<&SqlObject> =
            analysis.uses.iter().filter(|used| !line.defines(used, &analysis.common_table_expressions)).collect();
        // A missing table is reported once, not with each of its columns.
        let missing_tables: Vec<&QualifiedName> = missing
            .iter()
            .filter_map(|object| match object {
                SqlObject::Table(table) | SqlObject::AllColumns(table) => Some(table),
                _ => None,
            })
            .collect();
        let undefined: BTreeSet<String> = missing
            .iter()
            .filter_map(|object| match object {
                SqlObject::Table(table) | SqlObject::AllColumns(table) => Some(SqlObject::Table(table.clone())),
                SqlObject::Column { table, .. } if missing_tables.contains(&table) => None,
                other => Some((*other).clone()),
            })
            .map(|object| object.to_string())
            .collect();
        undefined.into_iter().collect()
    }

    /// The objects both migrations touch (as `first` names them), sorted.
    /// Names that may denote the same object count, e.g. `person` and
    /// `public.person`, and so do all columns of a relation and one of its
    /// columns. A column and its table do not: almost every migration on a
    /// table touches the table itself, and `touched_objects` lists the table
    /// next to the column anyway. Two migrations that share nothing can run
    /// in either order.
    pub fn shared_objects(&self, first: MigrationId, second: MigrationId) -> Vec<String> {
        let second_objects: Vec<&SqlObject> = touched(self.analysis(second)).collect();
        let shared: BTreeSet<String> = touched(self.analysis(first))
            .filter(|object| second_objects.iter().any(|other| may_overlap(object, other)))
            .map(ToString::to_string)
            .collect();
        shared.into_iter().collect()
    }

    /// The graph of the dependencies declared in the catalog's
    /// settings file. Detected dependencies are added separately.
    pub(crate) fn declared(catalog: &MigrationCatalog) -> Self {
        let mut graph = DependencyGraph::default();
        for migration in catalog.migrations() {
            for dependency in migration.files.depends_on {
                if let Some(depends_on) = catalog.find_migration(dependency.migration) {
                    graph.add(DependencyEdge {
                        migration: migration.id,
                        depends_on: depends_on.id,
                        reason: DependencyReason::Declared(dependency.reason.to_owned()),
                    });
                }
            }
        }
        graph
    }

    /// Add a dependency found in the SQL. A pair already linked keeps one
    /// edge; detected objects are merged into an existing detected edge.
    pub(crate) fn add_detected(&mut self, migration: MigrationId, depends_on: MigrationId, objects: Vec<String>) {
        let edges = self.edges.entry(migration).or_default();
        if let Some(DependencyEdge { reason: DependencyReason::Detected(known), .. }) = edges
            .iter_mut()
            .find(|edge| edge.depends_on == depends_on && matches!(edge.reason, DependencyReason::Detected(_)))
        {
            for object in objects {
                if !known.contains(&object) {
                    known.push(object);
                }
            }
            return;
        }
        edges.push(DependencyEdge { migration, depends_on, reason: DependencyReason::Detected(objects) });
    }

    fn add(&mut self, edge: DependencyEdge) {
        let edges = self.edges.entry(edge.migration).or_default();
        if !edges.contains(&edge) {
            edges.push(edge);
        }
    }

    /// What `migration` directly needs.
    pub fn dependencies_of(&self, migration: MigrationId) -> &[DependencyEdge] {
        self.edges.get(&migration).map_or(&[], Vec::as_slice)
    }

    /// Every edge.
    pub fn edges(&self) -> impl Iterator<Item = &DependencyEdge> {
        self.edges.values().flatten()
    }

    /// The selection plus, transitively, every migration it needs that
    /// `is_available` says the target already has (e.g. it is in the target
    /// release's lineage). Members come in `order` (typically the lineage
    /// the selection comes from); a member missing from `order` comes last.
    pub fn closure(
        &self,
        selection: &[MigrationId],
        is_available: impl Fn(MigrationId) -> bool,
        order: &[MigrationId],
    ) -> Vec<ClosureMember> {
        let selected: BTreeSet<MigrationId> = selection.iter().copied().collect();
        let mut members: BTreeMap<MigrationId, Vec<DependencyEdge>> =
            selection.iter().map(|migration| (*migration, Vec::new())).collect();
        let mut pending: Vec<MigrationId> = selection.to_vec();
        while let Some(migration) = pending.pop() {
            for edge in self.dependencies_of(migration) {
                if is_available(edge.depends_on) {
                    continue;
                }
                let needed_by = members.entry(edge.depends_on).or_insert_with(|| {
                    pending.push(edge.depends_on);
                    Vec::new()
                });
                if !needed_by.contains(edge) {
                    needed_by.push(edge.clone());
                }
            }
        }
        let position =
            |migration: &MigrationId| order.iter().position(|ordered| ordered == migration).unwrap_or(usize::MAX);
        let mut closure: Vec<ClosureMember> = members
            .into_iter()
            .map(|(migration, needed_by)| ClosureMember {
                migration,
                selected: selected.contains(&migration),
                needed_by,
            })
            .collect();
        closure.sort_by_key(|member| (position(&member.migration), member.migration));
        closure
    }

    /// What each of `migrations` needs and why, then the statements of
    /// theirs that were not analysed (to review by hand), as text.
    pub fn describe(&self, migrations: &[MigrationId]) -> String {
        let mut lines = Vec::new();
        for migration in migrations {
            lines.push(migration.to_string());
            let edges = self.dependencies_of(*migration);
            if edges.is_empty() {
                lines.push("  needs nothing".to_owned());
            }
            lines.extend(edges.iter().map(|edge| format!("  needs {}: {}", edge.depends_on, edge.reason)));
        }
        let unanalysed: Vec<String> = self
            .unanalysed()
            .filter(|(migration, _)| migrations.contains(migration))
            .map(|(migration, statement)| format!("  {migration}/{statement}"))
            .collect();
        if unanalysed.is_empty() {
            lines.push("\nevery statement was analysed".to_owned());
        } else {
            lines.push("\nreview by hand (not analysed; declare hidden dependencies in the settings file):".to_owned());
            lines.extend(unanalysed);
        }
        lines.join("\n")
    }
}

/// What the migrations of a release line (up to some migration) create.
struct LineDefinitions {
    definitions: Vec<Definition>,
    /// Relations created without a list of their columns (`CREATE TABLE ...
    /// AS`, views, `LIKE`): any column of them may exist.
    created_without_columns: Vec<QualifiedName>,
}

impl LineDefinitions {
    fn new(analyses: &[&MigrationAnalysis]) -> Self {
        let mut definitions = Vec::new();
        let mut created_without_columns = Vec::new();
        for analysis in analyses.iter().copied() {
            for definition in &analysis.defines {
                let Some(relation) = definition.object.table_name() else { continue };
                let lists_columns = analysis
                    .defines
                    .iter()
                    .any(|other| matches!(&other.object, SqlObject::Column { table, .. } if table == relation));
                if definition.change == Change::Create && !lists_columns {
                    created_without_columns.push(relation.clone());
                }
            }
            definitions.extend(analysis.defines.iter().cloned());
        }
        LineDefinitions { definitions, created_without_columns }
    }

    /// Whether `used` (a table or column; other kinds always count as
    /// defined) is created on the line. `local_names` are CTE names, which an
    /// unqualified table name may stand for.
    fn defines(&self, used: &SqlObject, local_names: &BTreeSet<String>) -> bool {
        match used {
            SqlObject::Table(table) | SqlObject::AllColumns(table) => {
                (table.schema.is_none() && local_names.contains(&table.name)) || self.defines_relation(table)
            }
            SqlObject::Column { table, column } => {
                (table.schema.is_none() && local_names.contains(&table.name)) || self.defines_column(table, column, 0)
            }
            _ => true,
        }
    }

    fn defines_relation(&self, relation: &QualifiedName) -> bool {
        self.definitions.iter().any(|definition| {
            !definition.object.is_unnamed()
                && definition.object.relation_name().is_some_and(|name| name.may_be_same_as(relation))
        })
    }

    fn defines_column(&self, table: &QualifiedName, column: &str, depth: usize) -> bool {
        let column_object = SqlObject::Column { table: table.clone(), column: column.to_owned() };
        if self.definitions.iter().any(|definition| definition.object.may_be_same_as(&column_object))
            || self.created_without_columns.iter().any(|created| created.may_be_same_as(table))
        {
            return true;
        }
        // A column of a parent appears in an inheriting table.
        depth < 32
            && self.definitions.iter().any(|definition| match &definition.object {
                SqlObject::Inherits { child, parent } => {
                    child.may_be_same_as(table) && self.defines_column(parent, column, depth + 1)
                }
                _ => false,
            })
    }
}

/// The objects an analysis defines or uses.
fn touched(analysis: Option<&MigrationAnalysis>) -> impl Iterator<Item = &SqlObject> {
    analysis
        .into_iter()
        .flat_map(|analysis| analysis.defines.iter().map(|definition| &definition.object).chain(&analysis.uses))
}

/// Whether two objects may be the same, counting all columns of a relation
/// as each of its columns and constraints.
fn may_overlap(first: &SqlObject, second: &SqlObject) -> bool {
    let all_columns_cover = match (first, second) {
        (SqlObject::AllColumns(table), other) | (other, SqlObject::AllColumns(table)) => {
            other.owning_table().is_some_and(|other_table| other_table.may_be_same_as(table))
        }
        _ => false,
    };
    first.may_be_same_as(second) || all_columns_cover
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{CatalogDefinition, EmbeddedMigrations};
    use crate::migration::{DeclaredDependency, DirectionFiles, EmbeddedMigration, SqlFile};
    use crate::release::ReleaseDefinition;
    use crate::sql_analysis::ANALYSIS_NOT_BUILT;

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

    /// R1 (base) ── development (d1 .. d6), where d4 needs d2, d2 needs
    /// base and d1, and d6 needs d5.
    fn catalog() -> MigrationCatalog {
        static MIGRATIONS: &[EmbeddedMigration] = &[
            migration("base", &[]),
            migration("d1", &[]),
            migration("d2", &[on("base"), on("d1")]),
            migration("d3", &[]),
            migration("d4", &[on("d2")]),
            migration("d5", &[]),
            migration("d6", &[on("d5")]),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["base"]),
            ReleaseDefinition::development("R1", &["d1", "d2", "d3", "d4", "d5", "d6"]),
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

    fn ids(closure: &[ClosureMember]) -> Vec<&'static str> {
        closure.iter().map(|member| member.migration.as_str()).collect()
    }

    #[test]
    fn closure_pulls_in_transitive_dependencies_in_lineage_order() {
        let catalog = catalog();
        let graph = DependencyGraph::declared(&catalog);
        let lineage = catalog.tree().lineage(catalog.tree().development());
        let in_r1 = catalog.tree().lineage(catalog.find_release("R1").unwrap());

        let closure = graph.closure(&[MigrationId::new("d4")], |migration| in_r1.contains(&migration), &lineage);
        assert_eq!(ids(&closure), ["d1", "d2", "d4"], "base is already in R1; d3, d5, d6 are not needed");
        assert!(closure[2].selected && !closure[0].selected);
        assert_eq!(closure[0].needed_by[0].migration.as_str(), "d2");
        assert_eq!(closure[0].needed_by[0].reason, DependencyReason::Declared("test".to_owned()));
    }

    #[test]
    fn independent_selections_stay_small() {
        let catalog = catalog();
        let graph = DependencyGraph::declared(&catalog);
        let lineage = catalog.tree().lineage(catalog.tree().development());
        let closure = graph.closure(&[MigrationId::new("d3"), MigrationId::new("d6")], |_| false, &lineage);
        assert_eq!(ids(&closure), ["d3", "d5", "d6"]);
    }

    #[test]
    fn for_catalog_without_analysis_assumes_every_earlier_migration() {
        let catalog = catalog();
        let graph = DependencyGraph::for_catalog(&catalog);
        let needs = |migration: &'static str| -> Vec<&'static str> {
            let mut needed: Vec<&'static str> = graph
                .dependencies_of(MigrationId::new(migration))
                .iter()
                .map(|edge| edge.depends_on.as_str())
                .collect();
            // A declared dependency may also be assumed: one id per edge pair.
            needed.sort_unstable();
            needed.dedup();
            needed
        };
        if ANALYSIS_AVAILABLE {
            // `SELECT 1` touches nothing, so only the declared edges remain.
            assert_eq!(needs("d3"), Vec::<&str>::new());
            assert_eq!(needs("d4"), ["d2"]);
        } else {
            assert_eq!(needs("d3"), ["base", "d1", "d2"]);
            assert_eq!(needs("d4"), ["base", "d1", "d2", "d3"]);
            assert!(graph.unanalysed().all(|(_, statement)| statement.reason == ANALYSIS_NOT_BUILT));
            let assumed = &graph.dependencies_of(MigrationId::new("d3"))[0];
            assert_eq!(assumed.reason.to_string(), format!("assumed: {ASSUMED_WITHOUT_ANALYSIS}"));
            let lineage = catalog.tree().lineage(catalog.tree().development());
            let closure = graph.closure(&[MigrationId::new("d3")], |_| false, &lineage);
            assert_eq!(ids(&closure), ["base", "d1", "d2", "d3"]);
        }
    }

    #[test]
    fn detected_edges_merge_objects() {
        let mut graph = DependencyGraph::default();
        let (later, earlier) = (MigrationId::new("d2"), MigrationId::new("d1"));
        graph.add_detected(later, earlier, vec!["table person".to_owned()]);
        graph.add_detected(later, earlier, vec!["column person.phone".to_owned(), "table person".to_owned()]);
        assert_eq!(
            graph.dependencies_of(later),
            [DependencyEdge {
                migration: later,
                depends_on: earlier,
                reason: DependencyReason::Detected(vec!["table person".to_owned(), "column person.phone".to_owned()]),
            }]
        );
    }

    /// R1 (`r1_create_person`) ── development, with migrations using what
    /// R1 created, what nothing creates, a CTE, a view and an inheriting table.
    #[cfg(feature = "sql-analysis")]
    fn catalog_with_sql() -> MigrationCatalog {
        const fn sql_migration(id: &'static str, sql: &'static [SqlFile]) -> EmbeddedMigration {
            EmbeddedMigration {
                id,
                up: DirectionFiles { pre: sql, post: &[], abort: None },
                down: DirectionFiles::EMPTY,
                depends_on: &[],
                copy_of: None,
            }
        }
        static MIGRATIONS: &[EmbeddedMigration] = &[
            sql_migration(
                "r1_create_person",
                &[SqlFile { file_name: "up.pre.sql", sql: "CREATE TABLE app.person (rid uuid, name text);" }],
            ),
            sql_migration(
                "d1_uses_known",
                &[SqlFile { file_name: "up.pre.sql", sql: "UPDATE person SET name = trim(name);" }],
            ),
            sql_migration(
                "d2_uses_unknown",
                &[SqlFile {
                    file_name: "up.pre.sql",
                    sql: "INSERT INTO audit_log (note) SELECT name FROM person WHERE nickname IS NULL;",
                }],
            ),
            sql_migration(
                "d3_uses_cte",
                &[SqlFile {
                    file_name: "up.pre.sql",
                    sql: "WITH recent AS (SELECT rid FROM person) SELECT rid FROM recent;",
                }],
            ),
            sql_migration(
                "d4_view",
                &[SqlFile { file_name: "up.pre.sql", sql: "CREATE VIEW person_names AS SELECT name FROM person;" }],
            ),
            sql_migration(
                "d5_uses_view_and_child",
                &[SqlFile {
                    file_name: "up.pre.sql",
                    sql: "CREATE TABLE employee () INHERITS (person);\nSELECT name FROM person_names UNION SELECT name FROM employee;",
                }],
            ),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["r1_create_person"]),
            ReleaseDefinition::development(
                "R1",
                &["d1_uses_known", "d2_uses_unknown", "d3_uses_cte", "d4_view", "d5_uses_view_and_child"],
            ),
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
    fn undefined_uses_are_tables_and_columns_no_migration_on_the_line_creates() {
        let catalog = catalog_with_sql();
        let graph = DependencyGraph::for_catalog(&catalog);
        let undefined = |id: &'static str| graph.undefined_uses(&catalog, MigrationId::new(id));
        // `person` is created as app.person; unqualified, it may be that table.
        assert_eq!(undefined("d1_uses_known"), Vec::<String>::new());
        assert_eq!(undefined("d2_uses_unknown"), ["column person.nickname", "table audit_log"]);
        // A CTE is not a missing table; a view's and an inheriting table's columns exist.
        assert_eq!(undefined("d3_uses_cte"), Vec::<String>::new());
        assert_eq!(undefined("d5_uses_view_and_child"), Vec::<String>::new());
        // Without an analysis nothing is reported.
        assert!(
            DependencyGraph::declared(&catalog)
                .undefined_uses(&catalog, MigrationId::new("d2_uses_unknown"))
                .is_empty()
        );
    }

    /// Each release's migrations are compared once, not once per line
    /// through them: the edges must be exactly those of comparing every line
    /// end's whole lineage, on a tree with patch lines off two releases.
    #[cfg(feature = "sql-analysis")]
    #[test]
    fn detected_edges_are_those_of_every_line_compared_whole() {
        use crate::sql_analysis::infer_dependencies;

        macro_rules! sql_migration {
            ($id:literal, $sql:literal) => {
                EmbeddedMigration {
                    id: $id,
                    up: DirectionFiles {
                        pre: &[SqlFile { file_name: "up.pre.sql", sql: $sql }],
                        post: &[],
                        abort: None,
                    },
                    down: DirectionFiles::EMPTY,
                    depends_on: &[],
                    copy_of: None,
                }
            };
        }
        static MIGRATIONS: &[EmbeddedMigration] = &[
            sql_migration!("r1_person", "CREATE TABLE person (rid uuid, name text);"),
            sql_migration!("r1_order", "CREATE TABLE purchase (rid uuid, person uuid);"),
            sql_migration!("p1_phone", "ALTER TABLE person ADD COLUMN phone text;"),
            sql_migration!("p1_use_phone", "UPDATE person SET phone = trim(phone);"),
            sql_migration!("r2_phone", "ALTER TABLE person ADD COLUMN phone text;"),
            sql_migration!(
                "r2_view",
                "CREATE VIEW person_purchases AS SELECT name FROM person JOIN purchase USING (rid);"
            ),
            sql_migration!("q1_drop_view", "DROP VIEW person_purchases;"),
            sql_migration!("d1_use_view", "SELECT name FROM person_purchases;"),
            sql_migration!("d2_drop_phone", "ALTER TABLE person DROP COLUMN phone;"),
        ];
        static RELEASES: &[ReleaseDefinition] = &[
            ReleaseDefinition::released("R1", None, &["r1_person", "r1_order"]),
            ReleaseDefinition::released("R1p1", Some("R1"), &["p1_phone", "p1_use_phone"]),
            ReleaseDefinition::released("R2", Some("R1"), &["r2_phone", "r2_view"]),
            ReleaseDefinition::released("R2p1", Some("R2"), &["q1_drop_view"]),
            ReleaseDefinition::development("R2", &["d1_use_view", "d2_drop_phone"]),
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

        let tree = catalog.tree();
        let mut expected = BTreeSet::new();
        for line_end in tree.releases().iter().filter(|release| release.children.is_empty()) {
            let lineage = tree.lineage(line_end.name);
            let ordered: Vec<(&str, &MigrationAnalysis)> =
                lineage.iter().map(|migration| (migration.as_str(), graph.analysis(*migration).unwrap())).collect();
            for dependency in infer_dependencies(&ordered) {
                expected.insert((dependency.migration, dependency.depends_on));
            }
        }
        let detected: BTreeSet<(String, String)> = graph
            .edges()
            .filter(|edge| matches!(edge.reason, DependencyReason::Detected(_)))
            .map(|edge| (edge.migration.as_str().to_owned(), edge.depends_on.as_str().to_owned()))
            .collect();
        assert!(expected.len() >= 6, "the tree must have edges on several lines: {expected:?}");
        assert_eq!(detected, expected);
    }
}
