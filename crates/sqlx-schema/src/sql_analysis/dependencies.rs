//! Dependencies between migrations, inferred from what they define and use.
//!
//! A migration M depends on an earlier migration E when M needs something E
//! did:
//!
//! - M uses or defines an object E defined (created, altered, renamed or
//!   dropped). Two migrations that only *alter* the same relation (say, each
//!   adds its own column) do not depend on each other.
//! - M uses or defines a column or constraint of a relation E created,
//!   renamed or dropped.
//! - M uses all columns of a relation (`SELECT *`, `INSERT` without a
//!   column list, a foreign key to the primary key) that E created or
//!   changed in any way, or a column of which E defined.
//! - M drops or renames an object that E used or defined (for a relation,
//!   also its columns and constraints), so it must come after E.
//! - M drops or renames an object X, and E removes something that depends on
//!   X (a view on X, a foreign key to X, a column of type X, transitively):
//!   without E, the drop would fail.
//! - M uses a column of a table that inherits from another (`INHERITS`, a
//!   partition): it also uses that column of the parent, which a later
//!   migration may have added.
//! - M uses all columns of a relation, which also covers its constraints and
//!   indexes (a foreign key or `ON CONFLICT` needs a unique one).
//! - M uses a type, function, operator or operator class that no earlier
//!   migration defines; it may come from an extension, so M depends on every
//!   earlier migration that creates or alters an extension. Dropping an
//!   extension depends on every earlier use of such objects.
//! - An object PostgreSQL names itself (an unnamed index or constraint, a
//!   `serial` column's sequence) is recorded as [`UNNAMED`](super::UNNAMED),
//!   which matches any name of its kind.
//! - M drops or renames a schema that E used objects in.
//!
//! The rules over-approximate: a false dependency only costs flexibility in
//! choosing migrations, a missed one breaks a release.

use std::collections::BTreeSet;

use super::{Change, Definition, MigrationAnalysis, QualifiedName, SqlObject};

/// Migration `migration` must run after `depends_on`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InferredDependency {
    /// The later migration.
    pub migration: String,
    /// The earlier migration it needs.
    pub depends_on: String,
    /// The objects of `depends_on` that cause the dependency.
    pub because: Vec<SqlObject>,
}

/// Infer dependencies among `ordered` migrations (id and analysis, in run
/// order). Each migration can only depend on migrations before it.
#[cfg(all(test, feature = "sql-analysis"))]
pub fn infer_dependencies(ordered: &[(&str, &MigrationAnalysis)]) -> Vec<InferredDependency> {
    infer_dependencies_from(ordered, 0)
}

/// Infer what the migrations of `ordered` (id and analysis, in run order)
/// from index `first` on need; each is compared with everything before it.
/// The earlier ones are left out because what they need was inferred
/// already, e.g. for an ancestor release.
pub fn infer_dependencies_from(ordered: &[(&str, &MigrationAnalysis)], first: usize) -> Vec<InferredDependency> {
    let mut dependencies = Vec::new();
    for (index, (migration, analysis)) in ordered.iter().enumerate().skip(first) {
        let earlier = &ordered[..index];
        let later = LaterMigration::new(analysis, earlier);
        for (earlier_migration, earlier_analysis) in earlier {
            let because = later.needed_from(earlier_analysis);
            if !because.is_empty() {
                dependencies.push(InferredDependency {
                    migration: (*migration).to_owned(),
                    depends_on: (*earlier_migration).to_owned(),
                    because: because.into_iter().collect(),
                });
            }
        }
    }
    dependencies
}

/// One thing a migration refers to: an object it uses (`change` is `None`)
/// or defines.
struct Reference {
    object: SqlObject,
    change: Option<Change>,
}

impl Reference {
    fn drops_or_renames(&self) -> bool {
        matches!(self.change, Some(Change::Drop | Change::Rename))
    }

    fn only_uses_or_alters(&self) -> bool {
        matches!(self.change, None | Some(Change::Alter))
    }
}

/// A migration, prepared for comparing with each earlier one.
struct LaterMigration {
    /// What it uses and defines, plus the parents' columns for every column
    /// of an inheriting table.
    references: Vec<Reference>,
    /// Objects that (transitively) depend on what it drops or renames: an
    /// earlier migration that removes one of them must run first.
    dependents_of_removed: Vec<SqlObject>,
    /// It uses a type, function, operator or operator class no earlier
    /// migration defines, which may come from an extension.
    needs_extensions: bool,
    /// It drops an extension, whose objects earlier migrations may use.
    drops_extension: bool,
}

impl LaterMigration {
    fn new(analysis: &MigrationAnalysis, earlier: &[(&str, &MigrationAnalysis)]) -> Self {
        let mut references: Vec<Reference> = analysis
            .uses
            .iter()
            .map(|object| Reference { object: object.clone(), change: None })
            .chain(
                analysis
                    .defines
                    .iter()
                    .map(|definition| Reference { object: definition.object.clone(), change: Some(definition.change) }),
            )
            .collect();
        references.extend(inherited_references(&references, earlier));
        let dependents_of_removed = dependents_of_removed(&references, earlier);
        let needs_extensions = analysis.uses.iter().filter(|object| may_come_from_extension(object)).any(|object| {
            !earlier.iter().any(|(_, earlier_analysis)| {
                earlier_analysis.defines.iter().any(|definition| definition.object.may_be_same_as(object))
            })
        });
        let drops_extension = analysis.defines.iter().any(|definition| {
            matches!(definition.object, SqlObject::Extension(_))
                && matches!(definition.change, Change::Drop | Change::Rename)
        });
        LaterMigration { references, dependents_of_removed, needs_extensions, drops_extension }
    }

    /// The objects of `earlier` this migration needs.
    fn needed_from(&self, earlier: &MigrationAnalysis) -> BTreeSet<SqlObject> {
        let mut needed = BTreeSet::new();
        for reference in &self.references {
            for definition in &earlier.defines {
                if requires_definition(reference, definition) {
                    needed.insert(definition.object.clone());
                }
            }
            if reference.drops_or_renames() {
                for used in &earlier.uses {
                    if removal_affects(&reference.object, used) {
                        needed.insert(used.clone());
                    }
                }
            }
        }
        for definition in &earlier.defines {
            if removes_part_of(definition, &self.dependents_of_removed) {
                needed.insert(definition.object.clone());
            }
        }
        if self.needs_extensions || self.drops_extension {
            needed.extend(
                earlier
                    .defines
                    .iter()
                    .filter(|definition| matches!(definition.object, SqlObject::Extension(_)))
                    .filter(|definition| matches!(definition.change, Change::Create | Change::Alter))
                    .map(|definition| definition.object.clone()),
            );
        }
        if self.drops_extension {
            // Anything not defined by a migration may belong to the extension.
            needed.extend(earlier.uses.iter().filter(|object| may_come_from_extension(object)).cloned());
        }
        needed
    }
}

/// Types, functions, operators and operator classes: kinds of objects an
/// extension creates without the migrations naming them.
fn may_come_from_extension(object: &SqlObject) -> bool {
    matches!(object, SqlObject::Type(_) | SqlObject::Function(_) | SqlObject::Operator(_) | SqlObject::OperatorClass(_))
}

/// For every column (or all columns) of a table that inherits from another
/// (per earlier `Inherits` links, transitively), the same column of the
/// parent: a column added to the parent later appears in the child.
fn inherited_references(references: &[Reference], earlier: &[(&str, &MigrationAnalysis)]) -> Vec<Reference> {
    let links: Vec<(&QualifiedName, &QualifiedName)> = earlier
        .iter()
        .flat_map(|(_, analysis)| &analysis.defines)
        .filter_map(|definition| match &definition.object {
            SqlObject::Inherits { child, parent } if definition.change == Change::Create => Some((child, parent)),
            _ => None,
        })
        .collect();
    let mut added: Vec<Reference> = Vec::new();
    let mut pending: Vec<SqlObject> = references.iter().map(|reference| reference.object.clone()).collect();
    while let Some(object) = pending.pop() {
        let Some(table) = object.owning_table() else { continue };
        for (child, parent) in &links {
            if !child.may_be_same_as(table) {
                continue;
            }
            let inherited = match &object {
                SqlObject::Column { column, .. } => {
                    SqlObject::Column { table: (*parent).clone(), column: column.clone() }
                }
                SqlObject::AllColumns(_) => SqlObject::AllColumns((*parent).clone()),
                _ => continue,
            };
            if !added.iter().any(|reference| reference.object == inherited) && added.len() < 1000 {
                pending.push(inherited.clone());
                added.push(Reference { object: inherited, change: None });
            }
        }
    }
    added
}

/// What depends on the objects a migration drops or renames, transitively:
/// the objects defined by every earlier migration that uses them (a view on
/// a dropped table, a table with a foreign key to it, a column of a dropped
/// type). Changes that only alter a relation are left out, so the set stays
/// close to the real dependents.
fn dependents_of_removed(references: &[Reference], earlier: &[(&str, &MigrationAnalysis)]) -> Vec<SqlObject> {
    let mut frontier: Vec<SqlObject> = references
        .iter()
        .filter(|reference| reference.drops_or_renames())
        .map(|reference| reference.object.clone())
        .collect();
    let mut dependents: Vec<SqlObject> = Vec::new();
    while !frontier.is_empty() {
        let mut next = Vec::new();
        for (_, analysis) in earlier {
            let uses_removed =
                analysis.uses.iter().any(|used| frontier.iter().any(|removed| removal_affects(removed, used)));
            if !uses_removed {
                continue;
            }
            for definition in &analysis.defines {
                let alters_relation = definition.change == Change::Alter && definition.object.relation_name().is_some();
                if !alters_relation && !dependents.contains(&definition.object) && !next.contains(&definition.object) {
                    next.push(definition.object.clone());
                }
            }
        }
        dependents.extend(next.iter().cloned());
        if dependents.len() > 10_000 {
            break;
        }
        frontier = next;
    }
    dependents
}

/// Whether `definition` removes (or renames) one of `dependents`, or part of
/// one: dropping a dependent view, a dependent column, a foreign key on a
/// dependent table.
fn removes_part_of(definition: &Definition, dependents: &[SqlObject]) -> bool {
    if !matches!(definition.change, Change::Drop | Change::Rename) {
        return false;
    }
    dependents.iter().any(|dependent| {
        dependent.may_be_same_as(&definition.object)
            || match (dependent.table_name(), definition.object.owning_table()) {
                (Some(relation), Some(table)) => relation.may_be_same_as(table),
                _ => false,
            }
    })
}

/// Whether `reference` (in a later migration) must come after `definition`.
fn requires_definition(reference: &Reference, definition: &Definition) -> bool {
    let object = &reference.object;
    let defined = &definition.object;
    // An object PostgreSQL names (in either migration) can only be the
    // other one when the later migration refers to an existing object by
    // name: creating something new does not depend on generated names.
    let names_can_match = !object.is_unnamed() && !(defined.is_unnamed() && reference.change == Some(Change::Create));
    if names_can_match && object.may_be_same_as(defined) {
        // Independent changes to the same relation, e.g. two added columns.
        let both_alter_a_relation =
            object.relation_name().is_some() && definition.change == Change::Alter && reference.only_uses_or_alters();
        return !both_alter_a_relation;
    }
    if let (Some(table), Some(defined_relation)) = (object.owning_table(), defined.table_name())
        && table.may_be_same_as(defined_relation)
    {
        // A column or constraint needs its relation to exist (under that name);
        // all columns also change whenever the relation is altered.
        return definition.change != Change::Alter || matches!(object, SqlObject::AllColumns(_));
    }
    if let (SqlObject::AllColumns(table), Some(defined_table)) = (object, defined.owning_table()) {
        return matches!(defined, SqlObject::Column { .. } | SqlObject::Constraint { .. })
            && table.may_be_same_as(defined_table);
    }
    if let (Some(relation), SqlObject::Inherits { child, parent }) = (object.table_name(), defined) {
        // Dropping or renaming either side needs the link's creator first,
        // and the link needs both tables.
        return (relation.may_be_same_as(child) || relation.may_be_same_as(parent)) && reference.drops_or_renames();
    }
    if reference.drops_or_renames() {
        return removal_affects(object, defined);
    }
    false
}

/// Whether removing (dropping or renaming) `removed` affects `other`.
fn removal_affects(removed: &SqlObject, other: &SqlObject) -> bool {
    if removed.may_be_same_as(other) {
        return true;
    }
    match removed {
        SqlObject::Schema(schema) => other.schema() == Some(schema.as_str()),
        SqlObject::Column { table, .. } => {
            matches!(other, SqlObject::AllColumns(other_table) if other_table.may_be_same_as(table))
        }
        _ => match (removed.table_name(), other) {
            (Some(relation), SqlObject::Inherits { child, parent }) => {
                relation.may_be_same_as(child) || relation.may_be_same_as(parent)
            }
            (Some(relation), other) => other.owning_table().is_some_and(|table| relation.may_be_same_as(table)),
            _ => false,
        },
    }
}
