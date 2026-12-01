//! The changes that turn one schema into another, as up and down SQL.
//!
//! What is generated: everything new (schemas, extensions, types,
//! sequences, functions, tables, columns, views, constraints, indexes,
//! triggers, row-level security, policies), changed defaults and
//! nullability, a column type widened without losing data (`varchar(n)` to
//! a longer one or to `text`, `numeric(p,s)` to `numeric`), new enum
//! labels, changed sequence options, and dropping and recreating what holds
//! no data (views, functions, constraints, indexes, triggers, policies).
//!
//! What is left to a person ([`ManualChange`]): dropping tables, columns,
//! sequences, types, schemas and extensions; other type changes (they
//! rewrite the table or can lose data); changes to collations, identity,
//! generated expressions, partitioning, composite types and domain base
//! types; removing or reordering enum labels; dropping a function that
//! something left to a person still uses; and every object the model
//! cannot describe. Data changes never show in a schema.
//!
//! A dropped column and an added one of the same type in the same table
//! may be a rename, which keeps the data; so may a dropped and an added
//! table with the same columns. The diff never decides: it asks
//! ([`SchemaDiff::rename_questions`]) and takes the answers in
//! [`SchemaDiffOptions`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::quote;
use super::render::{self, add_constraint, column_definition, create_index, create_policy, create_trigger};
use super::{
    Column, CompositeType, ConstraintKind, DatabaseSchema, Domain, EnumType, Function, Identity, IdentityKind,
    NamedStatement, QualifiedName, Sequence, Table, View,
};
use crate::error::Error;

/// Columns or tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum RenameKind {
    /// A column of a table that exists on both sides.
    Column,
    /// A table (in the same schema).
    Table,
}

/// An added object a dropped one may have become.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RenameCandidate {
    /// The added column's (or table's) name.
    pub name: String,
    /// How much besides the type matches: nullability, default and
    /// collation for columns (0 to 3); 3 for tables with the same columns.
    pub strength: u8,
}

/// A dropped column or table that may have been renamed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RenameQuestion {
    /// Column or table.
    pub kind: RenameKind,
    /// The table: the one holding the column, or the dropped table.
    pub table: QualifiedName,
    /// The dropped column (for a table, its name again).
    pub dropped: String,
    /// What it may have become, strongest match first.
    pub candidates: Vec<RenameCandidate>,
}

impl RenameQuestion {
    /// How an answer names the dropped object: `schema.table.column` or
    /// `schema.table`.
    pub fn subject(&self) -> String {
        match self.kind {
            RenameKind::Column => format!("{}.{}", self.table, quote::identifier(&self.dropped)),
            RenameKind::Table => self.table.to_string(),
        }
    }

    /// Whether `answer` answers this question.
    pub fn is_answered_by(&self, answer: &RenameAnswer) -> bool {
        self.matches(&answer.dropped)
    }

    fn matches(&self, written: &str) -> bool {
        let short = match self.kind {
            RenameKind::Column => {
                format!("{}.{}", quote::identifier(&self.table.name), quote::identifier(&self.dropped))
            }
            RenameKind::Table => quote::identifier(&self.table.name),
        };
        written == self.subject() || written == short
    }
}

impl fmt::Display for RenameQuestion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self.kind {
            RenameKind::Column => "column",
            RenameKind::Table => "table",
        };
        let candidates: Vec<String> = self
            .candidates
            .iter()
            .map(|candidate| {
                let strength = match candidate.strength {
                    3 => "same type and settings",
                    0 => "same type",
                    _ => "same type, some settings differ",
                };
                format!("{} ({strength})", candidate.name)
            })
            .collect();
        write!(formatter, "{what} {} was dropped; was it renamed to {}?", self.subject(), candidates.join(" or "))
    }
}

/// One answer: the dropped object (`[schema.]table.column` or
/// `[schema.]table`) and what it became, or `None` when it was not renamed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameAnswer {
    /// The dropped object, as the question's [`RenameQuestion::subject`]
    /// or without the schema.
    pub dropped: String,
    /// The new name; `None`: it was dropped, not renamed.
    pub renamed_to: Option<String>,
}

impl RenameAnswer {
    /// `person.full_name=display_name` (renamed) or `person.full_name=`
    /// (not renamed).
    pub fn parse(text: &str) -> Option<Self> {
        let (dropped, renamed_to) = text.split_once('=')?;
        let dropped = dropped.trim();
        if dropped.is_empty() {
            return None;
        }
        let renamed_to = renamed_to.trim();
        Some(RenameAnswer {
            dropped: dropped.to_owned(),
            renamed_to: (!renamed_to.is_empty()).then(|| renamed_to.to_owned()),
        })
    }
}

/// How to answer the questions a diff asks. Build it with
/// `SchemaDiffOptions { field: value, ..Default::default() }`.
#[derive(Clone, Debug, Default)]
pub struct SchemaDiffOptions {
    /// Answers to [`SchemaDiff::rename_questions`].
    pub renames: Vec<RenameAnswer>,
    /// Every question not answered in `renames` is answered "not a rename".
    pub no_renames: bool,
}

/// Something the diff leaves to a person.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ManualChange {
    /// The object, e.g. `column public.person.age`.
    pub object: String,
    /// What changes and why it is not generated.
    pub reason: String,
}

impl fmt::Display for ManualChange {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.object, self.reason)
    }
}

/// The generated migration and what is left to do.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SchemaDiffResult {
    /// The up SQL as files that commit one after another (`up.pre.sql`,
    /// `up.pre.2.sql`, ...; empty when nothing is generated): labels added
    /// to enums (PostgreSQL cannot use a label in the transaction that adds
    /// it), the main changes, each new index on an existing table built
    /// concurrently in a file of its own, constraints added `NOT VALID`,
    /// and their validation (which does not block writes).
    pub up: Vec<String>,
    /// The down SQL, undoing what `up` does in reverse order: enum labels
    /// the up SQL removed first, then the rest.
    pub down: Vec<String>,
    /// The renames, as answered.
    pub renames: Vec<String>,
    /// Changes left to a person; the last up file lists them in a comment
    /// at its end.
    pub manual: Vec<ManualChange>,
    /// What the down SQL cannot undo; the last down file lists them in a
    /// comment at its end.
    pub down_manual: Vec<ManualChange>,
    /// Things to know about the generated SQL (e.g. what fails when a
    /// table has rows).
    pub notes: Vec<String>,
}

impl SchemaDiffResult {
    /// Whether the two schemas are the same (nothing generated, nothing left).
    pub fn is_empty(&self) -> bool {
        self.up.is_empty() && self.manual.is_empty()
    }
}

impl fmt::Display for SchemaDiffResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return formatter.write_str("the schemas are the same; nothing to generate");
        }
        for rename in &self.renames {
            writeln!(formatter, "rename: {}", crate::error::printable(rename))?;
        }
        let statements: usize = self.up.iter().map(|file| file.matches(";\n").count()).sum();
        writeln!(formatter, "generated: {statements} statement(s)")?;
        if self.up.len() > 1 {
            writeln!(formatter, "the up SQL is {} files that commit one after another", self.up.len())?;
        }
        for change in &self.manual {
            writeln!(formatter, "by hand: {}", crate::error::printable(&change.to_string()))?;
        }
        for change in &self.down_manual {
            writeln!(formatter, "down by hand: {}", crate::error::printable(&change.to_string()))?;
        }
        for note in &self.notes {
            writeln!(formatter, "note: {}", crate::error::printable(note))?;
        }
        Ok(())
    }
}

/// One change: its up SQL and the down SQL undoing it.
#[derive(Default)]
struct Step {
    up: Vec<String>,
    down: Vec<String>,
    /// The existing object it changes, when what it names may be created
    /// late ([`Steps::place_creates`]).
    subject: Option<Subject>,
}

/// The existing table, domain or composite type a step changes.
struct Subject {
    /// Its key, e.g. `table public.t`.
    object: String,
    /// What the step adds to it, which what is created may need.
    adds: Option<Added>,
}

impl Subject {
    fn new(object: String) -> Self {
        Subject { object, adds: None }
    }
}

/// What a step adds to an existing object.
enum Added {
    /// A column or attribute (its quoted name).
    Part(String),
    /// A constraint (its key).
    Constraint(String),
}

/// The diff between the schema a database has and the one it should have.
#[derive(Clone, Debug)]
pub struct SchemaDiff {
    current: DatabaseSchema,
    desired: DatabaseSchema,
}

/// Phases of the up SQL, in order; the down SQL runs them backwards.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    /// Labels added to enums: committed before the rest when anything else
    /// changes, so it may use them.
    AddEnumLabel,
    Rename,
    /// Replica identities that change set back to the default first, so the
    /// index one uses may be dropped.
    ResetReplicaIdentity,
    DropPolicy,
    DropTrigger,
    /// Views dropped or recreated, with functions reading them, in reverse
    /// dependency order: before the constraints, since a view grouping by
    /// a primary key depends on it.
    DropView,
    DropForeignKey,
    DropConstraint,
    DropIndex,
    CreateNamespace,
    CreateObject,
    AlterTable,
    AddConstraint,
    /// After the constraints: a view grouping by a primary key needs it
    /// (functional dependency), and its down SQL drops the view first.
    /// With the views, in dependency order, what needs one of them or a
    /// column added in [`Phase::AlterTable`], and the changes of existing
    /// objects that need any of those ([`Steps::place_creates`]).
    CreateView,
    /// After every table is created (one needing a view comes late).
    SequenceOwner,
    CreateIndex,
    AddForeignKey,
    CreateTrigger,
    RowSecurity,
    ReplicaIdentity,
    CreatePolicy,
    /// Materialized views created here (`WITH NO DATA`) filled, once
    /// everything their queries may reach exists, each after those it
    /// reads (a function body leaves no dependency to create them by).
    RefreshMaterializedView,
    /// Last, once nothing (a column default, a domain) uses them.
    DropFunction,
    /// Enums whose labels are removed or reordered, rebuilt once the schema
    /// is the desired one otherwise (with what depends on them).
    RecreateEnum,
    /// After the main file: each new index on an existing table, built
    /// concurrently in a file of its own.
    CreateIndexConcurrently,
    /// Then, in a file of its own: checks and foreign keys on existing
    /// tables added `NOT VALID` (a brief lock, no scan).
    AddNotValid,
    /// Then: their validation (scans without blocking writes), and `SET
    /// NOT NULL` through a validated check.
    Validate,
}

impl Phase {
    /// Phases whose down SQL recreates objects as they were before the
    /// migration, with the names they had before any rename: in the down
    /// SQL they run after the renames are undone. (The down SQL of added
    /// enum labels rebuilds the type with what uses it, so it runs last.)
    fn restores_originals(self) -> bool {
        matches!(
            self,
            Phase::AddEnumLabel
                | Phase::ResetReplicaIdentity
                | Phase::DropPolicy
                | Phase::DropTrigger
                | Phase::DropForeignKey
                | Phase::DropConstraint
                | Phase::DropIndex
                | Phase::DropView
        )
    }
}

#[derive(Default)]
struct Steps {
    steps: BTreeMap<Phase, Vec<Step>>,
    /// The first down file: enum labels the up SQL removed, added back so
    /// the rest of the down SQL may use them.
    down_first: Vec<String>,
    manual: Vec<ManualChange>,
    down_manual: Vec<ManualChange>,
    notes: Vec<String>,
    /// Types, sequences, functions and tables to create, put in dependency
    /// order once all are known.
    creates: Vec<Creation>,
    /// Down SQL recreating functions the up SQL changed, as they were: run
    /// after the renames are undone and what was dropped is restored, since
    /// an original body may name a table by its old name (a `BEGIN ATOMIC`
    /// body, which PostgreSQL keeps in step with renames).
    restored_functions: Vec<String>,
    /// Functions are created or recreated: their bodies are not checked
    /// while the SQL runs, as for a rendered schema.
    function_bodies: bool,
    /// Names given to `SET NOT NULL` helper checks, per table.
    not_null_checks: BTreeSet<(QualifiedName, String)>,
}

impl Steps {
    fn add(&mut self, phase: Phase, up: impl Into<String>, down: impl Into<String>) {
        self.push(phase, None, up.into(), down.into());
    }

    /// A step changing `subject`, an existing object: placed after what it
    /// names that is created late.
    fn add_changing(&mut self, subject: Subject, phase: Phase, up: impl Into<String>, down: impl Into<String>) {
        self.push(phase, Some(subject), up.into(), down.into());
    }

    fn push(&mut self, phase: Phase, subject: Option<Subject>, up: String, down: String) {
        let down = if down.is_empty() { Vec::new() } else { vec![down] };
        self.steps.entry(phase).or_default().push(Step { up: vec![up], down, subject });
    }

    /// A name for the check that lets `SET NOT NULL` skip its scan, used by
    /// no constraint of the table on either side nor by another such check
    /// of this migration; at most 63 bytes. It ends in `_check`, never in
    /// `_not_null[N]` like PostgreSQL 18's own names for NOT NULL
    /// constraints, which are not in the model (and keep their name through
    /// a column rename, so any `<table>_<x>_not_null` may be taken).
    fn not_null_check_name(&mut self, current: &Table, desired: &Table, column: &str) -> String {
        let taken = |name: &str| {
            current.constraints.iter().chain(&desired.constraints).any(|constraint| constraint.name == name)
                || self.not_null_checks.contains(&(desired.name.clone(), name.to_owned()))
        };
        let mut number = 0_u32;
        let name = loop {
            let suffix = if number == 0 { "_not_null_check".to_owned() } else { format!("_not_null_check{number}") };
            let mut base = format!("{}_{column}", desired.name.name);
            let mut end = base.len().min(63_usize.saturating_sub(suffix.len()));
            while !base.is_char_boundary(end) {
                end -= 1;
            }
            base.truncate(end);
            let name = format!("{base}{suffix}");
            if !taken(&name) {
                break name;
            }
            number += 1;
        };
        self.not_null_checks.insert((desired.name.clone(), name.clone()));
        name
    }

    /// A step with only down SQL.
    fn add_down(&mut self, phase: Phase, down: impl Into<String>) {
        self.steps.entry(phase).or_default().push(Step { up: Vec::new(), down: vec![down.into()], subject: None });
    }

    fn manual(&mut self, object: impl Into<String>, reason: impl Into<String>) {
        self.manual.push(ManualChange { object: object.into(), reason: reason.into() });
    }

    fn note(&mut self, note: impl Into<String>) {
        self.notes.push(note.into());
    }

    /// The pending creations in the desired schema's dependency order,
    /// ahead of the other changes of their phase, and the changes of
    /// existing objects placed among them that need one of the late ones.
    ///
    /// After the column changes and constraints ([`Phase::CreateView`]):
    /// views, what needs a constraint, what names a column or attribute
    /// that an existing table or composite type it depends on gains (a
    /// `BEGIN ATOMIC` body reading a new column), and what needs any of
    /// those (a function reading a view, a table whose default calls such
    /// a function, ...). The rest before them ([`Phase::CreateObject`]), so
    /// column changes and constraints may use them. A change of an existing
    /// table, domain or composite type that names a late object it needs (a
    /// default or check calling such a function), or a column such a change
    /// adds, joins the late ones, which go in dependency order: each after
    /// what it needs, so the down SQL undoes it first.
    fn place_creates(&mut self, desired: &DatabaseSchema) {
        let order = render::creation_keys(desired);
        let dependencies = render::creation_dependencies(desired);
        let needs_of = |key: &str| dependencies.get(key).map_or(&[][..], Vec::as_slice);
        let mut creates = std::mem::take(&mut self.creates);
        creates.sort_by_key(|creation| order.iter().position(|item| *item == creation.key).unwrap_or(usize::MAX));
        self.function_bodies |= creates.iter().any(|creation| creation.key.starts_with("function "));
        // The columns and attributes existing objects gain.
        let added: Vec<(String, String)> = self
            .steps
            .values()
            .flatten()
            .filter_map(|step| match &step.subject {
                Some(Subject { object, adds: Some(Added::Part(name)) }) => Some((object.clone(), name.clone())),
                _ => None,
            })
            .collect();
        // Views, what needs a constraint (added with the constraints) and
        // what names a column added with the column changes.
        let names_added_part = |creation: &Creation| {
            let needs = needs_of(&creation.key);
            added.iter().any(|(object, name)| needs.contains(object) && mentions(&creation.up, name))
        };
        let mut late: BTreeSet<String> = creates
            .iter()
            .filter(|creation| {
                is_view_key(&creation.key)
                    || needs_of(&creation.key).iter().any(|need| need.starts_with("constraint "))
                    || names_added_part(creation)
            })
            .map(|creation| creation.key.clone())
            .collect();
        loop {
            let before = late.len();
            for creation in &creates {
                if needs_of(&creation.key).iter().any(|need| late.contains(need)) {
                    late.insert(creation.key.clone());
                }
            }
            if late.len() == before {
                break;
            }
        }
        let mut early_steps = Vec::new();
        let mut late_nodes = Vec::new();
        for creation in creates {
            let is_late = late.contains(&creation.key);
            let mut down = creation.down;
            if let Some(restore) = creation.restore {
                if is_late {
                    // Undone before what it needs (a view, a column) is
                    // dropped, while the renames are still in place.
                    match restore.late_undo {
                        // A header change's down SQL drops it already.
                        LateUndo::Drop(drop) => {
                            if down.is_empty() {
                                down = drop;
                            }
                        }
                        LateUndo::Replace(renamed) => {
                            down = [down, renamed]
                                .into_iter()
                                .filter(|text| !text.is_empty())
                                .collect::<Vec<_>>()
                                .join("\n");
                        }
                        LateUndo::Manual(reason) => {
                            self.down_manual.push(ManualChange { object: creation.key.clone(), reason });
                        }
                    }
                }
                self.restored_functions.push(restore.original);
            }
            let down = if down.is_empty() { Vec::new() } else { vec![down] };
            let step = Step { up: vec![creation.up], down, subject: None };
            if is_late {
                let needs = needs_of(&creation.key).to_vec();
                late_nodes.push(LateNode { key: Some(creation.key), needs, step });
            } else {
                early_steps.push(step);
            }
        }
        late_nodes.extend(self.take_steps_needing(&late, needs_of, &quoted_names(desired)));
        let late_steps = LateNode::in_dependency_order(late_nodes);
        for (phase, placed) in [(Phase::CreateObject, early_steps), (Phase::CreateView, late_steps)] {
            let phase = self.steps.entry(phase).or_default();
            let others = std::mem::take(phase);
            phase.extend(placed);
            phase.extend(others);
        }
    }

    /// Take out the changes of existing objects before the late creations
    /// that name a `late` object their object needs (`names`: the quoted
    /// name of each object by key; an object not found counts as named), or
    /// a column or attribute such a change adds to the same object.
    fn take_steps_needing<'needs>(
        &mut self,
        late: &BTreeSet<String>,
        needs_of: impl Fn(&str) -> &'needs [String],
        names: &BTreeMap<String, String>,
    ) -> Vec<LateNode> {
        let mut candidates: Vec<(Phase, Step)> = Vec::new();
        for phase in [Phase::CreateObject, Phase::AlterTable, Phase::AddConstraint] {
            if let Some(steps) = self.steps.get_mut(&phase) {
                candidates.extend(std::mem::take(steps).into_iter().map(|step| (phase, step)));
            }
        }
        let late_needs = |step: &Step| -> Vec<String> {
            let Some(subject) = &step.subject else { return Vec::new() };
            let text = step.up.join("\n");
            needs_of(&subject.object)
                .iter()
                .filter(|need| late.contains(*need) && names.get(*need).is_none_or(|name| mentions(&text, name)))
                .cloned()
                .collect()
        };
        let mut moved: Vec<bool> = candidates.iter().map(|(_, step)| !late_needs(step).is_empty()).collect();
        loop {
            let mut changed = false;
            for index in 0..candidates.len() {
                if moved[index] {
                    continue;
                }
                let needs_moved_part = candidates.iter().zip(&moved).any(|((_, other), other_moved)| {
                    *other_moved && LateNode::uses_part_of(&candidates[index].1, other)
                });
                if needs_moved_part {
                    moved[index] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut taken = Vec::new();
        for ((phase, step), moved) in candidates.into_iter().zip(moved) {
            if moved {
                taken.push(LateNode { key: None, needs: late_needs(&step), step });
            } else {
                self.steps.entry(phase).or_default().push(step);
            }
        }
        taken
    }
}

/// A late creation or a change of an existing object placed among them.
struct LateNode {
    /// The key of what it creates (`None` for a change of an existing object).
    key: Option<String>,
    /// The keys of the objects it needs.
    needs: Vec<String>,
    step: Step,
}

impl LateNode {
    /// Whether `step` names a column or attribute `other` (a change of the
    /// same object) adds.
    fn uses_part_of(step: &Step, other: &Step) -> bool {
        let (Some(subject), Some(Subject { object, adds: Some(Added::Part(name)) })) = (&step.subject, &other.subject)
        else {
            return false;
        };
        !std::ptr::eq(step, other) && subject.object == *object && step.up.iter().any(|up| mentions(up, name))
    }

    /// Whether this must come after `other`: it needs what `other`
    /// creates, a constraint `other` adds, or a column or attribute
    /// `other` adds to an object it needs and whose name it uses.
    fn waits_for(&self, other: &LateNode) -> bool {
        if other.key.as_ref().is_some_and(|key| self.needs.contains(key)) {
            return true;
        }
        if Self::uses_part_of(&self.step, &other.step) {
            return true;
        }
        match &other.step.subject {
            Some(Subject { adds: Some(Added::Constraint(key)), .. }) => self.needs.contains(key),
            Some(Subject { object, adds: Some(Added::Part(name)) }) => {
                self.key.is_some() && self.needs.contains(object) && self.step.up.iter().any(|up| mentions(up, name))
            }
            _ => false,
        }
    }

    /// The steps of `nodes`, each after those it waits for (in the given
    /// order otherwise, and where they wait for each other).
    fn in_dependency_order(mut nodes: Vec<LateNode>) -> Vec<Step> {
        let mut ordered = Vec::with_capacity(nodes.len());
        while !nodes.is_empty() {
            let ready = (0..nodes.len()).position(|index| {
                !nodes.iter().enumerate().any(|(other, node)| other != index && nodes[index].waits_for(node))
            });
            ordered.push(nodes.remove(ready.unwrap_or(0)).step);
        }
        ordered
    }
}

/// The quoted (unqualified) name of each dependency-ordered object of
/// `schema`, by key: what a definition calling or naming it shows.
fn quoted_names(schema: &DatabaseSchema) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    let mut add = |key: String, name: &QualifiedName| {
        names.insert(key, quote::identifier(&name.name));
    };
    for item in &schema.enums {
        add(format!("enum {}", item.name), &item.name);
    }
    for item in &schema.domains {
        add(format!("domain {}", item.name), &item.name);
    }
    for item in &schema.composite_types {
        add(format!("type {}", item.name), &item.name);
    }
    for item in &schema.sequences {
        add(format!("sequence {}", item.name), &item.name);
    }
    for item in &schema.functions {
        add(format!("function {}", item.signature()), &item.name);
    }
    for item in &schema.tables {
        add(format!("table {}", item.name), &item.name);
    }
    for item in &schema.views {
        add(view_key(item), &item.name);
    }
    names
}

/// The key of constraint `name` of `table` in dependencies.
fn constraint_key(table: &QualifiedName, name: &str) -> String {
    format!("constraint {table}.{}", quote::identifier(name))
}

/// Whether `key` names a view or materialized view.
fn is_view_key(key: &str) -> bool {
    key.starts_with("view ") || key.starts_with("materialized view ")
}

/// An object created (or a function replaced) in dependency order.
struct Creation {
    /// Its key, e.g. `function public.f(integer)`.
    key: String,
    up: String,
    /// The down SQL in reverse order of the changes (may be empty).
    down: String,
    /// What a replaced function was, recreated by the down SQL.
    restore: Option<Restore>,
}

/// A replaced function's definition before the migration, for the down SQL.
struct Restore {
    /// As it was, with the names it had: recreated after the renames are
    /// undone ([`Steps::restored_functions`]).
    original: String,
    /// How the down SQL undoes a replacement placed late, before what the
    /// new definition needs (a view, a column) is dropped.
    late_undo: LateUndo,
}

/// How the down SQL undoes a late replacement while the renames are still
/// in place; [`Restore::original`] is recreated once they are undone.
enum LateUndo {
    /// Nothing uses it: dropped (this statement).
    Drop(String),
    /// Something uses it: replaced by the definition it had with the renames
    /// applied (as PostgreSQL keeps a `BEGIN ATOMIC` body in step with them).
    Replace(String),
    /// Something uses it and the renames cannot be applied to its body
    /// reliably: left to a person (why).
    Manual(String),
}

/// A column rename the migration makes.
struct ColumnRename {
    /// Its table.
    table: QualifiedName,
    from: String,
    to: String,
}

impl Creation {
    fn new(key: impl Into<String>, up: impl Into<String>, down: impl Into<String>) -> Self {
        Creation { key: key.into(), up: up.into(), down: down.into(), restore: None }
    }
}

/// Whether `from` can become `to` without rewriting the table or losing
/// data (only the cases PostgreSQL documents as metadata-only).
fn is_safe_widening(from: &str, to: &str) -> bool {
    let length = |text: &str, prefix: &str| -> Option<Option<u32>> {
        let rest = text.strip_prefix(prefix)?;
        if rest.is_empty() {
            return Some(None);
        }
        rest.strip_prefix('(')?.strip_suffix(')')?.parse().ok().map(Some)
    };
    if let (Some(from_length), Some(to_length)) = (length(from, "character varying"), length(to, "character varying")) {
        return match (from_length, to_length) {
            (_, None) => true,
            (Some(from_length), Some(to_length)) => to_length >= from_length,
            (None, Some(_)) => false,
        };
    }
    if length(from, "character varying").is_some() && to == "text" {
        return true;
    }
    from.starts_with("numeric(") && to == "numeric"
}

/// Sets of named statements compared by name: added, removed, changed.
fn by_name(statements: &[NamedStatement]) -> BTreeMap<&str, &NamedStatement> {
    statements.iter().map(|statement| (statement.name.as_str(), statement)).collect()
}

fn view_key(view: &View) -> String {
    format!("{} {}", if view.materialized { "materialized view" } else { "view" }, view.name)
}

/// A view with its indexes, replica identity and triggers.
fn create_view_with_parts(view: &View) -> String {
    view_with_parts(render::create_view(view), view)
}

/// A view with its indexes and triggers, a materialized view created `WITH
/// NO DATA` (filled at the end of the migration, [`render::refreshes`]).
fn create_empty_view_with_parts(view: &View) -> String {
    view_with_parts(render::create_view_empty(view), view)
}

fn view_with_parts(create: String, view: &View) -> String {
    let mut statements = vec![create];
    statements.extend(view.indexes.iter().map(|index| create_index(None, &index.definition)));
    statements
        .extend(view.replica_identity.iter().map(|identity| render::set_replica_identity(&view.name, Some(identity))));
    statements.extend(view.triggers.iter().map(|trigger| create_trigger(&view.name, trigger)));
    statements.join("\n")
}

fn drop_view(view: &View) -> String {
    let kind = if view.materialized { "MATERIALIZED VIEW" } else { "VIEW" };
    format!("DROP {kind} {};", view.name.sql())
}

fn sequence_alter(sequence: &Sequence) -> String {
    let options = &sequence.options;
    format!(
        "ALTER SEQUENCE {} AS {} INCREMENT BY {} MINVALUE {} MAXVALUE {} START WITH {} CACHE {} {};",
        sequence.name.sql(),
        sequence.data_type,
        options.increment,
        options.min_value,
        options.max_value,
        options.start,
        options.cache,
        if options.cycle { "CYCLE" } else { "NO CYCLE" }
    )
}

fn sequence_owner(sequence: &Sequence) -> String {
    let owner = sequence.owned_by.as_ref().map_or_else(
        || "NONE".to_owned(),
        |owner| format!("{}.{}", owner.table.sql(), quote::identifier(&owner.column)),
    );
    format!("ALTER SEQUENCE {} OWNED BY {owner};", sequence.name.sql())
}

impl SchemaDiff {
    /// The diff from `current` (what the database has) to `desired`.
    pub fn new(current: DatabaseSchema, desired: DatabaseSchema) -> Self {
        SchemaDiff { current, desired }
    }

    /// Dropped columns and tables that may have been renamed: a column
    /// dropped and one of the same type added in the same table; a table
    /// dropped and one with the same columns added in the same schema.
    pub fn rename_questions(&self) -> Vec<RenameQuestion> {
        let mut questions = Vec::new();
        for table in &self.current.tables {
            if let Some(desired) = self.desired.table(&table.name) {
                for dropped in table.columns.iter().filter(|column| desired.column(&column.name).is_none()) {
                    let mut candidates: Vec<RenameCandidate> = desired
                        .columns
                        .iter()
                        .filter(|added| table.column(&added.name).is_none() && added.data_type == dropped.data_type)
                        .map(|added| RenameCandidate {
                            name: added.name.clone(),
                            strength: u8::from(added.not_null == dropped.not_null)
                                + u8::from(added.default == dropped.default)
                                + u8::from(added.collation == dropped.collation),
                        })
                        .collect();
                    candidates
                        .sort_by(|left, right| right.strength.cmp(&left.strength).then(left.name.cmp(&right.name)));
                    if !candidates.is_empty() {
                        questions.push(RenameQuestion {
                            kind: RenameKind::Column,
                            table: table.name.clone(),
                            dropped: dropped.name.clone(),
                            candidates,
                        });
                    }
                }
            }
        }
        let shape = |table: &Table| -> Vec<(String, String)> {
            let mut columns: Vec<(String, String)> =
                table.columns.iter().map(|column| (column.name.clone(), column.data_type.clone())).collect();
            columns.sort();
            columns
        };
        for dropped in self.current.tables.iter().filter(|table| self.desired.table(&table.name).is_none()) {
            let candidates: Vec<RenameCandidate> = self
                .desired
                .tables
                .iter()
                .filter(|added| {
                    added.name.schema == dropped.name.schema
                        && self.current.table(&added.name).is_none()
                        && shape(added) == shape(dropped)
                })
                .map(|added| RenameCandidate { name: added.name.name.clone(), strength: 3 })
                .collect();
            if !candidates.is_empty() {
                questions.push(RenameQuestion {
                    kind: RenameKind::Table,
                    table: dropped.name.clone(),
                    dropped: dropped.name.name.clone(),
                    candidates,
                });
            }
        }
        questions
    }

    /// The answers to every question, or why they are incomplete or wrong.
    fn resolve_answers(&self, options: &SchemaDiffOptions) -> Result<Vec<(RenameQuestion, String)>, Error> {
        let questions = self.rename_questions();
        let mut problems = Vec::new();
        let mut renames = Vec::new();
        for answer in &options.renames {
            let matching: Vec<&RenameQuestion> =
                questions.iter().filter(|question| question.matches(&answer.dropped)).collect();
            match matching.as_slice() {
                [] => problems.push(format!(
                    "--rename {}: no dropped column or table of that name may have been renamed",
                    answer.dropped
                )),
                [question] => {
                    if let Some(new_name) = &answer.renamed_to {
                        if question.candidates.iter().any(|candidate| &candidate.name == new_name) {
                            renames.push(((*question).clone(), new_name.clone()));
                        } else {
                            problems.push(format!(
                                "--rename {}={new_name}: {new_name} is not an added {} of the same type",
                                answer.dropped,
                                if question.kind == RenameKind::Column { "column" } else { "table" }
                            ));
                        }
                    }
                }
                _ => problems.push(format!("--rename {}: name the schema too, the name is ambiguous", answer.dropped)),
            }
        }
        if !options.no_renames {
            for question in &questions {
                if !options.renames.iter().any(|answer| question.matches(&answer.dropped)) {
                    problems.push(format!(
                        "{question} Answer with --rename {}=<new name>, --rename {}= (not a rename) or --no-renames",
                        question.subject(),
                        question.subject()
                    ));
                }
            }
        }
        let mut targets = BTreeSet::new();
        for (question, new_name) in &renames {
            if !targets.insert((question.table.clone(), question.kind, new_name.clone())) {
                problems.push(format!(
                    "{new_name} is the new name of more than one dropped {}",
                    match question.kind {
                        RenameKind::Column => "column",
                        RenameKind::Table => "table",
                    }
                ));
            }
        }
        if problems.is_empty() { Ok(renames) } else { Err(Error::refused(problems.join("\n"))) }
    }

    /// Generate the migration, answering the rename questions as `options`
    /// says. Refuses when a question is unanswered or an answer does not fit.
    pub fn generate(&self, options: &SchemaDiffOptions) -> Result<SchemaDiffResult, Error> {
        let renames = self.resolve_answers(options)?;
        let mut steps = Steps::default();
        let mut current = self.current.clone();
        let mut rename_report = Vec::new();
        let mut table_renames = BTreeMap::new();
        let mut column_renames = Vec::new();
        for (question, new_name) in &renames {
            match question.kind {
                RenameKind::Column => {
                    steps.add(
                        Phase::Rename,
                        format!(
                            "ALTER TABLE {} RENAME COLUMN {} TO {};",
                            question.table.sql(),
                            quote::identifier(&question.dropped),
                            quote::identifier(new_name)
                        ),
                        format!(
                            "ALTER TABLE {} RENAME COLUMN {} TO {};",
                            question.table.sql(),
                            quote::identifier(new_name),
                            quote::identifier(&question.dropped)
                        ),
                    );
                    rename_column(&mut current, &question.table, &question.dropped, new_name);
                    column_renames.push(ColumnRename {
                        table: question.table.clone(),
                        from: question.dropped.clone(),
                        to: new_name.clone(),
                    });
                    rename_report.push(format!("column {} -> {new_name}", question.subject()));
                }
                RenameKind::Table => {
                    let renamed = QualifiedName::new(question.table.schema.clone(), new_name.clone());
                    steps.add(
                        Phase::Rename,
                        format!("ALTER TABLE {} RENAME TO {};", question.table.sql(), quote::identifier(new_name)),
                        format!("ALTER TABLE {} RENAME TO {};", renamed.sql(), quote::identifier(&question.dropped)),
                    );
                    rename_table(&mut current, &question.table, &renamed);
                    table_renames.insert(renamed.clone(), question.table.clone());
                    rename_report.push(format!("table {} -> {new_name}", question.subject()));
                }
            }
        }
        // A cycle among new objects that no part added later breaks cannot
        // be created (one through an existing object is: what it needs
        // already exists).
        let existing: BTreeSet<String> = render::creation_keys(&current).into_iter().collect();
        if let Some(cycle) = self
            .desired
            .unbreakable_cycles()
            .into_iter()
            .find(|cycle| cycle.objects.iter().all(|object| !existing.contains(object)))
        {
            return Err(Error::refused(cycle.to_string()));
        }
        let differ = Differ {
            current: &current,
            original: &self.current,
            table_renames: &table_renames,
            column_renames: &column_renames,
            desired: &self.desired,
        };
        differ.run(&mut steps);
        Ok(finish(steps, rename_report))
    }
}

/// Assemble the up and down files from the steps.
fn finish(steps: Steps, renames: Vec<String>) -> SchemaDiffResult {
    let up_of = |select: &dyn Fn(Phase) -> bool| -> Vec<String> {
        steps
            .steps
            .iter()
            .filter(|(phase, _)| select(**phase))
            .flat_map(|(_, phase)| phase.iter())
            .flat_map(|step| step.up.clone())
            .collect()
    };
    let separate = |phase: Phase| {
        matches!(phase, Phase::AddEnumLabel | Phase::CreateIndexConcurrently | Phase::AddNotValid | Phase::Validate)
    };
    let mut main = up_of(&|phase| !separate(phase));
    // Down: undo the new state (new names), then the renames, then
    // recreate what was dropped and the functions replaced (as they were,
    // old names), and last rebuild enums with added labels.
    let down_of = |select: &dyn Fn(Phase) -> bool| -> Vec<String> {
        steps
            .steps
            .iter()
            .rev()
            .filter(|(phase, _)| select(**phase))
            .flat_map(|(_, phase)| phase.iter().rev())
            .flat_map(|step| step.down.clone())
            .collect::<Vec<String>>()
    };
    let mut down = down_of(&|phase| phase != Phase::Rename && !phase.restores_originals());
    down.extend(down_of(&|phase| phase == Phase::Rename));
    down.extend(down_of(&|phase| phase.restores_originals() && phase != Phase::AddEnumLabel));
    down.extend(steps.restored_functions.iter().cloned());
    down.extend(down_of(&|phase| phase == Phase::AddEnumLabel));
    if steps.function_bodies {
        // A function in SQL may use a table created after it in the same
        // migration; `pg_dump` turns the check off the same way.
        for statements in [&mut main, &mut down] {
            if !statements.is_empty() {
                statements.insert(0, "SET LOCAL check_function_bodies = off;".to_owned());
            }
        }
    }
    let join = |statements: Vec<String>| {
        if statements.is_empty() {
            String::new()
        } else {
            let mut text = statements.join("\n\n");
            text.push('\n');
            text
        }
    };
    let mut up = vec![join(up_of(&|phase| phase == Phase::AddEnumLabel)), join(main)];
    up.extend(
        up_of(&|phase| phase == Phase::CreateIndexConcurrently).into_iter().map(|statement| join(vec![statement])),
    );
    up.push(join(up_of(&|phase| phase == Phase::AddNotValid)));
    up.push(join(up_of(&|phase| phase == Phase::Validate)));
    let mut up: Vec<String> = up.into_iter().filter(|file| !file.is_empty()).collect();
    append_manual(&mut up, &steps.manual);
    let mut down: Vec<String> =
        [join(steps.down_first), join(down)].into_iter().filter(|file| !file.is_empty()).collect();
    append_manual(&mut down, &steps.down_manual);
    SchemaDiffResult { up, down, renames, manual: steps.manual, down_manual: steps.down_manual, notes: steps.notes }
}

/// List `changes` in a comment at the end of the last of `files`.
fn append_manual(files: &mut Vec<String>, changes: &[ManualChange]) {
    if changes.is_empty() {
        return;
    }
    if files.is_empty() {
        files.push(String::new());
    }
    let Some(sql) = files.last_mut() else { return };
    if !sql.is_empty() {
        sql.push('\n');
    }
    sql.push_str("-- Left to do by hand (sqlx-schema does not generate these):\n");
    for change in changes {
        sql.push_str(&format!("--   {}\n", crate::error::printable(&change.to_string()).replace('\n', " ")));
    }
}

/// Whether `character` may continue an unquoted identifier.
fn is_word_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || character == '$'
}

/// Replace whole-word occurrences of `from` in `text` (identifiers in
/// definitions after a rename, quoted as definitions quote them), outside
/// string literals (`'...'`, `E'...'`, dollar-quoted) and other quoted
/// identifiers, which a rename leaves alone. A wrong match only makes an
/// object look changed, so it is dropped and recreated: the up SQL creates
/// the desired definition and the down SQL the original one, both correct.
fn replace_word(text: &str, from: &str, to: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut index = 0;
    while let Some(rest) = text.get(index..)
        && let Some(character) = rest.chars().next()
    {
        let before = text[..index].chars().next_back();
        if !from.is_empty()
            && rest.starts_with(from)
            && !before.is_some_and(is_word_character)
            && !rest[from.len()..].chars().next().is_some_and(is_word_character)
        {
            result.push_str(to);
            index += from.len();
            continue;
        }
        let quoted = match character {
            '\'' => {
                // `E'...'` takes backslash escapes.
                let escapes = before.is_some_and(|letter| letter == 'E' || letter == 'e')
                    && !text[..index - 1].chars().next_back().is_some_and(is_word_character);
                Some(quoted_length(rest, '\'', escapes))
            }
            '"' => Some(quoted_length(rest, '"', false)),
            '$' if !before.is_some_and(is_word_character) => dollar_quoted_length(rest),
            _ => None,
        };
        let length = quoted.unwrap_or(character.len_utf8());
        result.push_str(&rest[..length]);
        index += length;
    }
    result
}

/// The length of the string literal or quoted identifier `text` starts
/// with (opened by `quote`, which doubled stands for itself; with
/// `escapes`, a backslash escapes the next character); all of `text` when
/// it does not end.
fn quoted_length(text: &str, quote: char, escapes: bool) -> usize {
    let mut characters = text.char_indices().skip(1);
    while let Some((position, character)) = characters.next() {
        if escapes && character == '\\' {
            characters.next();
        } else if character == quote {
            if text[position + 1..].starts_with(quote) {
                characters.next();
            } else {
                return position + 1;
            }
        }
    }
    text.len()
}

/// The length of the dollar-quoted string (`$tag$...$tag$`) `text` starts
/// with, if it starts with one (`$1` is a parameter); all of `text` when
/// it does not end.
fn dollar_quoted_length(text: &str) -> Option<usize> {
    let tag_length = text[1..].find('$')? + 2;
    let tag = &text[..tag_length];
    let name = &tag[1..tag_length - 1];
    let starts_well = name.chars().next().is_none_or(|first| first.is_alphabetic() || first == '_');
    if !starts_well || !name.chars().all(|character| character.is_alphanumeric() || character == '_') {
        return None;
    }
    Some(text[tag_length..].find(tag).map_or(text.len(), |end| tag_length + end + tag_length))
}

/// Whether `text` has `word` as a whole word (an identifier, quoted as
/// definitions quote it). Conservative: a string or another object's
/// identifier of that name counts too.
fn mentions(text: &str, word: &str) -> bool {
    let mut rest = text;
    let mut before = None;
    while let Some(position) = rest.find(word) {
        let previous = rest[..position].chars().next_back().or(before);
        let after = rest[position + word.len()..].chars().next();
        if !word.is_empty() && !previous.is_some_and(is_word_character) && !after.is_some_and(is_word_character) {
            return true;
        }
        before = word.chars().next_back();
        rest = &rest[position + word.len()..];
    }
    false
}

/// What PostgreSQL rewrites when column `from` of `table_name` becomes
/// `to`: the column, in the table and its partitions (which get the same
/// rename) their partition keys, constraints, indexes, triggers, policies
/// and generated expressions, the columns foreign keys of any table reference, and the
/// sequence owned by it.
fn rename_column(schema: &mut DatabaseSchema, table_name: &QualifiedName, from: &str, to: &str) {
    let (quoted_from, quoted_to) = (quote::identifier(from), quote::identifier(to));
    let mut renamed = BTreeSet::from([table_name.clone()]);
    loop {
        let before = renamed.len();
        for table in &schema.tables {
            if table.partition_of.as_ref().is_some_and(|partition| renamed.contains(&partition.parent)) {
                renamed.insert(table.name.clone());
            }
        }
        if renamed.len() == before {
            break;
        }
    }
    for table in schema.tables.iter_mut().filter(|table| renamed.contains(&table.name)) {
        if let Some(key) = &mut table.partition_key {
            *key = replace_word(key, &quoted_from, &quoted_to);
        }
        for column in &mut table.columns {
            if column.name == from {
                column.name = to.to_owned();
            }
            if let Some(generated) = &mut column.generated {
                generated.expression = replace_word(&generated.expression, &quoted_from, &quoted_to);
            }
        }
        for constraint in &mut table.constraints {
            constraint.definition = replace_word(&constraint.definition, &quoted_from, &quoted_to);
        }
        for statement in table.indexes.iter_mut().chain(table.triggers.iter_mut()) {
            statement.definition = replace_word(&statement.definition, &quoted_from, &quoted_to);
        }
        for policy in &mut table.policies {
            for expression in [&mut policy.using, &mut policy.with_check].into_iter().flatten() {
                *expression = replace_word(expression, &quoted_from, &quoted_to);
            }
        }
    }
    // Foreign keys of other tables print the referenced columns by name.
    for table in schema.tables.iter_mut().filter(|table| !renamed.contains(&table.name)) {
        for constraint in &mut table.constraints {
            let Some(key) = foreign_key(&constraint.definition) else { continue };
            if key.table != *table_name || !key.referenced.iter().any(|column| column == from) {
                continue;
            }
            let list = |columns: &mut dyn Iterator<Item = &str>| -> String {
                format!(
                    "REFERENCES {}({})",
                    key.table.sql(),
                    columns.map(quote::identifier).collect::<Vec<_>>().join(", ")
                )
            };
            let old_text = list(&mut key.referenced.iter().map(String::as_str));
            let new_text =
                list(&mut key.referenced.iter().map(|column| if column == from { to } else { column.as_str() }));
            // Not found as printed: the key looks changed and is dropped and
            // added again, which is correct too.
            constraint.definition = constraint.definition.replacen(&old_text, &new_text, 1);
        }
    }
    for sequence in &mut schema.sequences {
        if let Some(owner) = &mut sequence.owned_by
            && &owner.table == table_name
            && owner.column == from
        {
            owner.column = to.to_owned();
        }
    }
}

fn rename_table(schema: &mut DatabaseSchema, from: &QualifiedName, to: &QualifiedName) {
    let (old_sql, new_sql) = (from.sql(), to.sql());
    let (old_key, new_key) = (format!("table {from}"), format!("table {to}"));
    // The table's constraints (`constraint schema.table.name`) move with it.
    let (old_constraint, new_constraint) = (format!("constraint {from}."), format!("constraint {to}."));
    let follow = |dependencies: &mut Vec<String>| {
        for dependency in dependencies {
            if let Some(name) = dependency.strip_prefix(&old_constraint) {
                *dependency = format!("{new_constraint}{name}");
            }
        }
    };
    for view in &mut schema.views {
        follow(&mut view.depends_on);
    }
    for function in &mut schema.functions {
        follow(&mut function.depends_on);
    }
    for table in &mut schema.tables {
        if &table.name == from {
            table.name = to.clone();
        }
        if let Some(partition) = &mut table.partition_of
            && &partition.parent == from
        {
            partition.parent = to.clone();
        }
        for constraint in &mut table.constraints {
            constraint.definition = replace_word(&constraint.definition, &old_sql, &new_sql);
        }
        for statement in table.indexes.iter_mut().chain(table.triggers.iter_mut()) {
            statement.definition = replace_word(&statement.definition, &old_sql, &new_sql);
        }
        for dependency in table.depends_on.iter_mut().chain(table.own_depends_on.iter_mut()) {
            if *dependency == old_key {
                dependency.clone_from(&new_key);
            }
        }
    }
    for view in &mut schema.views {
        view.definition = replace_word(&view.definition, &old_sql, &new_sql);
        for dependency in &mut view.depends_on {
            if *dependency == old_key {
                dependency.clone_from(&new_key);
            }
        }
    }
    // A function depends on a table only through a SQL-standard body
    // (`BEGIN ATOMIC`, `RETURN`), which PostgreSQL keeps in step with the
    // rename; a body in a string keeps the name it was written with.
    for function in &mut schema.functions {
        if function.depends_on.contains(&old_key) {
            function.definition = replace_word(&function.definition, &old_sql, &new_sql);
            for dependency in &mut function.depends_on {
                if *dependency == old_key {
                    dependency.clone_from(&new_key);
                }
            }
        }
    }
    for sequence in &mut schema.sequences {
        if let Some(owner) = &mut sequence.owned_by
            && &owner.table == from
        {
            owner.table = to.clone();
        }
    }
}

/// Works out the steps from `current` (renames applied) to `desired`.
///
/// Whether an object changes is decided on `current`; what the down SQL
/// recreates comes from `original` (before the renames), because it runs
/// after the renames are undone.
struct Differ<'schema> {
    current: &'schema DatabaseSchema,
    original: &'schema DatabaseSchema,
    /// Renamed tables: new name to old.
    table_renames: &'schema BTreeMap<QualifiedName, QualifiedName>,
    /// Renamed columns, in the order they are renamed.
    column_renames: &'schema [ColumnRename],
    desired: &'schema DatabaseSchema,
}

impl Differ<'_> {
    fn run(&self, steps: &mut Steps) {
        self.namespaces(steps);
        self.enums(steps);
        self.domains(steps);
        self.composite_types(steps);
        self.sequences(steps);
        let blocked = self.views_blocked_by_manual_changes();
        let rebuilt = self.objects_to_rebuild(steps, &blocked);
        self.functions(steps, &rebuilt);
        self.tables(steps, &rebuilt);
        self.views(steps, &rebuilt, &blocked);
        steps.place_creates(self.desired);
        self.unsupported(steps);
    }

    fn namespaces(&self, steps: &mut Steps) {
        for schema in self.desired.schemas.iter().filter(|schema| !self.current.schemas.contains(schema)) {
            steps.add(
                Phase::CreateNamespace,
                format!("CREATE SCHEMA {};", quote::identifier(schema)),
                format!("DROP SCHEMA {};", quote::identifier(schema)),
            );
        }
        for schema in self.current.schemas.iter().filter(|schema| !self.desired.schemas.contains(schema)) {
            steps.manual(
                format!("schema {}", quote::identifier(schema)),
                "dropped; drop it (and what is left in it) by hand",
            );
        }
        for extension in render::extension_order(self.desired) {
            match self.current.extensions.iter().find(|current| current.name == extension.name) {
                None => steps.add(
                    Phase::CreateNamespace,
                    format!(
                        "CREATE EXTENSION IF NOT EXISTS {} WITH SCHEMA {};",
                        quote::identifier(&extension.name),
                        quote::identifier(&extension.schema)
                    ),
                    format!("DROP EXTENSION {};", quote::identifier(&extension.name)),
                ),
                Some(current) if current.schema != extension.schema => steps.manual(
                    format!("extension {}", quote::identifier(&extension.name)),
                    format!("moves from schema {} to {}", current.schema, extension.schema),
                ),
                Some(_) => {}
            }
        }
        for extension in &self.current.extensions {
            if !self.desired.extensions.iter().any(|desired| desired.name == extension.name) {
                steps.manual(
                    format!("extension {}", quote::identifier(&extension.name)),
                    "dropped; dropping it drops its objects too",
                );
            }
        }
    }

    /// Objects of the current schema that depend on `key`.
    fn used_by(&self, key: &str) -> Vec<String> {
        let mut users = Vec::new();
        let mut check = |object: String, depends_on: &[String]| {
            if depends_on.iter().any(|dependency| dependency == key) {
                users.push(object);
            }
        };
        let current = self.current;
        for item in &current.domains {
            check(format!("domain {}", item.name), &item.depends_on);
        }
        for item in &current.functions {
            check(format!("function {}", item.signature()), &item.depends_on);
        }
        for item in &current.tables {
            check(format!("table {}", item.name), &item.depends_on);
            check(format!("table {}", item.name), &item.parts_depend_on);
        }
        for item in &current.views {
            check(view_key(item), &item.depends_on);
            check(view_key(item), &item.parts_depend_on);
        }
        users.dedup();
        users
    }

    fn create_object(&self, steps: &mut Steps, key: &str, drop: String) {
        if let Some(create) = render::create_statement(self.desired, key) {
            steps.creates.push(Creation::new(key, create, drop));
            // Parts closing a dependency cycle, added once what they need exists.
            steps.creates.extend(
                render::parts_added_later(self.desired, key)
                    .into_iter()
                    .map(|(part_key, create, drop)| Creation::new(part_key, create, drop)),
            );
        }
    }

    fn enums(&self, steps: &mut Steps) {
        for desired in &self.desired.enums {
            let key = format!("enum {}", desired.name);
            match self.current.enums.iter().find(|current| current.name == desired.name) {
                None => self.create_object(steps, &key, format!("DROP TYPE {};", desired.name.sql())),
                Some(current) if current.labels != desired.labels => self.enum_labels(steps, current, desired),
                Some(_) => {}
            }
        }
        for current in &self.current.enums {
            if !self.desired.enums.iter().any(|desired| desired.name == current.name) {
                steps.manual(format!("enum {}", current.name), "dropped; drop it by hand once nothing uses it");
            }
        }
    }

    /// Labels a direction lacks are added first (in place, committed before
    /// the rest may use them); when labels go away or change order, the type
    /// is rebuilt at the end of that direction.
    fn enum_labels(&self, steps: &mut Steps, current: &EnumType, desired: &EnumType) {
        let object = format!("enum {}", desired.name);
        for statement in label_additions(&desired.name, &current.labels, &desired.labels) {
            steps.add(Phase::AddEnumLabel, statement, "");
        }
        // Labels the up SQL removes are added back first by the down SQL;
        // when the rebuild is left to a person, it removes none.
        let mut removes_labels = false;
        if !adds_labels_only(&current.labels, &desired.labels) {
            let in_database = self.schema_with_manual_changes_left();
            match recreate_enum(&in_database, &desired.name, &desired.labels, Some(&self.later_files())) {
                Ok(sql) => {
                    removes_labels = true;
                    steps.add(Phase::RecreateEnum, sql, "");
                    steps.note(format!(
                        "{object}: labels are removed or reordered, so the up SQL rebuilds the type; rows holding a \
                         removed label make it fail"
                    ));
                }
                Err(reason) => steps.manual(object.clone(), format!("labels removed or reordered; {reason}")),
            }
        }
        if removes_labels {
            steps.down_first.extend(label_additions(&current.name, &desired.labels, &current.labels));
        }
        if !adds_labels_only(&desired.labels, &current.labels) {
            // `original` is the schema before the migration, which the down
            // SQL has restored when it gets here.
            match recreate_enum(self.original, &current.name, &current.labels, None) {
                Ok(sql) => {
                    steps.add_down(Phase::AddEnumLabel, sql);
                    steps.note(format!(
                        "{object}: the down SQL rebuilds the type with its old labels; rows holding a new label make \
                         it fail"
                    ));
                }
                Err(reason) => steps.down_manual.push(ManualChange {
                    object,
                    reason: format!("the down SQL cannot remove the new labels: {reason}"),
                }),
            }
        }
    }

    /// The desired schema with what is left to a person still as it is:
    /// what the database has at the end of the main up file, where the
    /// enum rebuild runs. Tables, columns, domains and composite types
    /// dropped by hand are still there (less the foreign keys dropped
    /// because a key they use goes), so are column types and generated
    /// expressions changed by hand, composite types whose attributes
    /// change by hand, domains whose base type or collation changes by
    /// hand, views left to a person, and functions left because such
    /// objects use them.
    fn schema_with_manual_changes_left(&self) -> DatabaseSchema {
        let mut schema = self.desired.clone();
        let later = self.later_files();
        for table in &mut schema.tables {
            let Some(current) = self.current.table(&table.name) else { continue };
            for column in &mut table.columns {
                let Some(before) = current.column(&column.name) else { continue };
                if before.data_type != column.data_type && !is_safe_widening(&before.data_type, &column.data_type) {
                    column.data_type.clone_from(&before.data_type);
                }
                column.generated.clone_from(&before.generated);
            }
            for column in &current.columns {
                if table.column(&column.name).is_none() {
                    table.columns.push(column.clone());
                }
            }
        }
        for current in &self.current.tables {
            if self.desired.table(&current.name).is_none() {
                let mut table = current.clone();
                table.constraints.retain(|constraint| !later.needs_dropped_key(constraint));
                schema.tables.push(table);
            }
        }
        // A base type or collation change is left to a person too.
        schema.domains.retain(|desired| {
            self.current.domains.iter().all(|current| {
                current.name != desired.name
                    || (current.base_type == desired.base_type && current.collation == desired.collation)
            })
        });
        let left: Vec<Domain> = self
            .current
            .domains
            .iter()
            .filter(|domain| !schema.domains.iter().any(|kept| kept.name == domain.name))
            .cloned()
            .collect();
        schema.domains.extend(left);
        // Attributes dropped, changed or reordered are left to a person too
        // (only ones added at the end are generated).
        schema.composite_types.retain(|desired| {
            self.current
                .composite_types
                .iter()
                .all(|current| current.name != desired.name || desired.attributes.starts_with(&current.attributes))
        });
        let left: Vec<CompositeType> = self
            .current
            .composite_types
            .iter()
            .filter(|item| !schema.composite_types.iter().any(|kept| kept.name == item.name))
            .cloned()
            .collect();
        schema.composite_types.extend(left);
        schema.functions.extend(
            self.current
                .functions
                .iter()
                .filter(|function| {
                    !self.desired.functions.iter().any(|desired| desired.signature() == function.signature())
                        && !self.users_left_in_place(function).is_empty()
                })
                .cloned(),
        );
        let blocked = self.views_blocked_by_manual_changes();
        schema.views.retain(|view| !blocked.contains(&view_key(view)));
        schema.views.extend(self.current.views.iter().filter(|view| blocked.contains(&view_key(view))).cloned());
        schema
    }

    fn domains(&self, steps: &mut Steps) {
        for desired in &self.desired.domains {
            let key = format!("domain {}", desired.name);
            match self.current.domains.iter().find(|current| current.name == desired.name) {
                None => self.create_object(steps, &key, format!("DROP DOMAIN {};", desired.name.sql())),
                Some(current) => domain_changes(steps, current, desired),
            }
        }
        for current in &self.current.domains {
            if !self.desired.domains.iter().any(|desired| desired.name == current.name) {
                steps.manual(format!("domain {}", current.name), "dropped; drop it by hand once nothing uses it");
            }
        }
    }

    fn composite_types(&self, steps: &mut Steps) {
        for desired in &self.desired.composite_types {
            let key = format!("type {}", desired.name);
            match self.current.composite_types.iter().find(|current| current.name == desired.name) {
                None => self.create_object(steps, &key, format!("DROP TYPE {};", desired.name.sql())),
                Some(current) if current.attributes != desired.attributes => composite_changes(steps, current, desired),
                Some(_) => {}
            }
        }
        for current in &self.current.composite_types {
            if !self.desired.composite_types.iter().any(|desired| desired.name == current.name) {
                steps.manual(format!("type {}", current.name), "dropped; drop it by hand once nothing uses it");
            }
        }
    }

    fn sequences(&self, steps: &mut Steps) {
        for desired in &self.desired.sequences {
            let key = format!("sequence {}", desired.name);
            match self.current.sequences.iter().find(|current| current.name == desired.name) {
                None => {
                    self.create_object(steps, &key, format!("DROP SEQUENCE {};", desired.name.sql()));
                    if desired.owned_by.is_some() {
                        // Undone first in the down SQL, so dropping the
                        // column or table leaves the sequence to drop.
                        steps.add(
                            Phase::SequenceOwner,
                            sequence_owner(desired),
                            format!("ALTER SEQUENCE {} OWNED BY NONE;", desired.name.sql()),
                        );
                    }
                }
                Some(current) => {
                    if current.data_type != desired.data_type || current.options != desired.options {
                        steps.add(Phase::CreateObject, sequence_alter(desired), sequence_alter(current));
                    }
                    if current.owned_by != desired.owned_by {
                        steps.add(Phase::SequenceOwner, sequence_owner(desired), sequence_owner(current));
                    }
                }
            }
        }
        for current in &self.current.sequences {
            if !self.desired.sequences.iter().any(|desired| desired.name == current.name) {
                steps.manual(format!("sequence {}", current.name), "dropped; drop it by hand (its value is lost)");
            }
        }
    }

    /// Functions, except those `rebuilt` around a view or constraint they
    /// depend on ([`Differ::views`] drops and creates those).
    fn functions(&self, steps: &mut Steps, rebuilt: &BTreeSet<String>) {
        for desired in &self.desired.functions {
            let key = format!("function {}", desired.signature());
            if rebuilt.contains(&key) {
                continue;
            }
            match self.current.functions.iter().find(|current| current.signature() == desired.signature()) {
                None => self.create_object(steps, &key, render::drop_routine(desired)),
                Some(current) if current.kind != desired.kind || header(current) != header(desired) => {
                    // `CREATE OR REPLACE` cannot change the result type,
                    // parameter names or defaults, or the kind.
                    let used_by = self.used_by(&key);
                    if used_by.is_empty() {
                        let up = render::create_statement(self.desired, &key).unwrap_or_default();
                        steps.creates.push(Creation {
                            key,
                            up: format!("{}\n{up}", render::drop_routine(current)),
                            down: render::drop_routine(desired),
                            restore: Some(self.restore(current)),
                        });
                    } else {
                        steps.manual(
                            key,
                            format!(
                                "its result type, parameters or kind change and {} use it: drop and recreate them by hand",
                                used_by.join(", ")
                            ),
                        );
                    }
                }
                Some(current) if current.definition != desired.definition => {
                    if let Some(create) = render::create_statement(self.desired, &key) {
                        steps.creates.push(Creation {
                            key,
                            up: create,
                            down: String::new(),
                            restore: Some(self.restore(current)),
                        });
                    }
                }
                Some(_) => {}
            }
        }
        for current in &self.current.functions {
            let key = format!("function {}", current.signature());
            if !rebuilt.contains(&key)
                && !self.desired.functions.iter().any(|desired| desired.signature() == current.signature())
            {
                let kept_users = self.users_left_in_place(current);
                if kept_users.is_empty() {
                    steps.add(Phase::DropFunction, render::drop_routine(current), statement_text(&current.definition));
                    steps.function_bodies = true;
                } else {
                    // As for those users: dropping their parts to drop it
                    // would change how they behave until a person drops them.
                    steps.manual(
                        key,
                        format!(
                            "dropped, but {} (left to a person) still use it: drop it by hand after them",
                            kept_users.join(", ")
                        ),
                    );
                }
            }
        }
    }

    /// What uses dropped `function` and is still there when it is dropped:
    /// tables and domains dropped by hand, columns dropped by hand (or
    /// whose generated expression changes by hand) whose default or
    /// expression calls it, views left to a person, and functions and
    /// domains whose change is left to a person. Conservative: a false
    /// user only leaves the function to a person.
    fn users_left_in_place(&self, function: &Function) -> Vec<String> {
        let key = format!("function {}", function.signature());
        let calls = |expression: &str| mentions(expression, &quote::identifier(&function.name.name));
        let blocked_views = self.views_blocked_by_manual_changes();
        let mut users = Vec::new();
        for table in &self.current.tables {
            if !table.depends_on.contains(&key) && !table.parts_depend_on.contains(&key) {
                continue;
            }
            let Some(desired) = self.desired.table(&table.name) else {
                users.push(format!("table {}", table.name));
                continue;
            };
            for column in &table.columns {
                let left = match desired.column(&column.name) {
                    None => true,
                    Some(kept) => kept.generated != column.generated,
                };
                let expressions =
                    column.default.iter().chain(column.generated.as_ref().map(|generated| &generated.expression));
                if left && expressions.into_iter().any(|expression| calls(expression)) {
                    users.push(format!("column {}.{}", table.name, quote::identifier(&column.name)));
                }
            }
        }
        for domain in self.current.domains.iter().filter(|domain| domain.depends_on.contains(&key)) {
            let left =
                self.desired.domains.iter().find(|desired| desired.name == domain.name).is_none_or(|desired| {
                    desired.base_type != domain.base_type || desired.collation != domain.collation
                });
            if left {
                users.push(format!("domain {}", domain.name));
            }
        }
        for view in &self.current.views {
            let view_name = view_key(view);
            if blocked_views.contains(&view_name)
                && (view.depends_on.contains(&key) || view.parts_depend_on.contains(&key))
            {
                users.push(view_name);
            }
        }
        for user in self.current.functions.iter().filter(|user| user.depends_on.contains(&key)) {
            // Its body uses the function; it stays as it is when its
            // header changes and something uses it.
            let left =
                self.desired.functions.iter().find(|desired| desired.signature() == user.signature()).is_some_and(
                    |desired| {
                        (desired.kind != user.kind || header(desired) != header(user))
                            && !self.used_by(&format!("function {}", user.signature())).is_empty()
                    },
                );
            if left {
                users.push(format!("function {}", user.signature()));
            }
        }
        users
    }

    /// How the down SQL recreates `function` (current, renames applied).
    fn restore(&self, function: &Function) -> Restore {
        let late_undo = if self.used_by(&format!("function {}", function.signature())).is_empty() {
            LateUndo::Drop(render::drop_routine(function))
        } else {
            match self.with_column_renames(function) {
                Ok(definition) => LateUndo::Replace(statement_text(&definition)),
                Err(reason) => LateUndo::Manual(reason),
            }
        };
        Restore { original: statement_text(&self.original_definition(function)), late_undo }
    }

    /// `function`'s definition (table renames applied) with the column
    /// renames applied to a body that depends on their table, as PostgreSQL
    /// keeps a `BEGIN ATOMIC` body in step with them. An error when the old
    /// name may name something else there too: a parameter, or a column of
    /// another relation or attribute of a type it depends on.
    fn with_column_renames(&self, function: &Function) -> Result<String, String> {
        let mut definition = function.definition.clone();
        for rename in self.column_renames {
            let table_key = format!("table {}", rename.table);
            let from = quote::identifier(&rename.from);
            if !function.depends_on.contains(&table_key) || !mentions(&definition, &from) {
                continue;
            }
            let names_other = mentions(&header(function).join("\n"), &from)
                || function.depends_on.iter().filter(|dependency| **dependency != table_key).any(|dependency| {
                    self.current.tables.iter().any(|table| {
                        format!("table {}", table.name) == *dependency && table.column(&rename.from).is_some()
                    }) || self.current.composite_types.iter().any(|item| {
                        format!("type {}", item.name) == *dependency
                            && item.attributes.iter().any(|attribute| attribute.name == rename.from)
                    }) || self
                        .current
                        .views
                        .iter()
                        .any(|view| view_key(view) == *dependency && mentions(&view.definition, &from))
                });
            if names_other {
                return Err(format!(
                    "its new body needs what the down SQL drops, so the down SQL restores its old body first, but \
                     cannot tell which {from} in it is column {}.{from} (renamed to {}): replace it by hand with \
                     its old body, reading the new name, before the down SQL drops what the new one needs",
                    rename.table,
                    quote::identifier(&rename.to)
                ));
            }
            definition = replace_word(&definition, &from, &quote::identifier(&rename.to));
        }
        Ok(definition)
    }

    /// `function`'s definition before the renames.
    fn original_definition(&self, function: &Function) -> String {
        self.original
            .functions
            .iter()
            .find(|original| original.signature() == function.signature())
            .unwrap_or(function)
            .definition
            .clone()
    }

    /// The table `name` (after renames) had before them.
    fn original_table(&self, name: &QualifiedName) -> Option<&Table> {
        self.original.table(self.table_renames.get(name).unwrap_or(name))
    }

    /// What the files after the main one add.
    fn later_files(&self) -> LaterFiles<'_> {
        LaterFiles::new(self.current, self.desired)
    }

    /// Tables; the policies of one reading a view `rebuilt` around a change
    /// (in a subquery) are dropped before it and created again after it.
    fn tables(&self, steps: &mut Steps, rebuilt: &BTreeSet<String>) {
        let later = self.later_files();
        let added = self.desired.tables.iter().filter(|table| self.current.table(&table.name).is_none());
        for table in added {
            self.create_object(steps, &format!("table {}", table.name), format!("DROP TABLE {};", table.name.sql()));
            TableParts {
                current: None,
                original: None,
                desired: table,
                rebuild_dependents: false,
                rebuild_policies: false,
                later: &later,
            }
            .diff(steps);
        }
        // Of a table's parts only a policy can read a view.
        let reads_rebuilt_view = |table: &Table| {
            table.parts_depend_on.iter().any(|dependency| is_view_key(dependency) && rebuilt.contains(dependency))
        };
        for current in &self.current.tables {
            match self.desired.table(&current.name) {
                None => {
                    // Its foreign keys that need a key dropped here go first
                    // (and come back in the down SQL, as they were before
                    // any rename); the table stays.
                    let original = self.original_table(&current.name).unwrap_or(current);
                    for constraint in
                        current.constraints.iter().filter(|constraint| later.needs_dropped_key(constraint))
                    {
                        let restored =
                            original.constraints.iter().find(|item| item.name == constraint.name).unwrap_or(constraint);
                        steps.add(
                            Phase::DropForeignKey,
                            format!(
                                "ALTER TABLE {} DROP CONSTRAINT {};",
                                current.name.sql(),
                                quote::identifier(&constraint.name)
                            ),
                            add_constraint(original, restored),
                        );
                    }
                    if reads_rebuilt_view(current) {
                        // Kept as it is until a person drops the table.
                        let table = current.name.sql();
                        for policy in &current.policies {
                            let restored =
                                original.policies.iter().find(|item| item.name == policy.name).unwrap_or(policy);
                            let drop = format!("DROP POLICY {} ON {table};", quote::identifier(&policy.name));
                            steps.add(Phase::DropPolicy, drop.clone(), create_policy(original, restored));
                            steps.add(Phase::CreatePolicy, create_policy(current, policy), drop);
                        }
                    }
                    steps.manual(format!("table {}", current.name), "dropped; drop it by hand (loses its rows)");
                }
                Some(desired) => {
                    self.table_changes(steps, current, desired);
                    // PostgreSQL refuses to change a column's type while a
                    // policy or trigger condition uses it.
                    let type_changes = current.columns.iter().any(|column| {
                        desired.column(&column.name).is_some_and(|other| other.data_type != column.data_type)
                    });
                    TableParts {
                        current: Some(current),
                        original: self.original_table(&current.name),
                        desired,
                        rebuild_dependents: type_changes,
                        rebuild_policies: reads_rebuilt_view(current),
                        later: &later,
                    }
                    .diff(steps);
                }
            }
        }
    }

    /// Whether the default of `column` of `table` (desired) calls a
    /// function whose `BEGIN ATOMIC` body reads that column: such a new
    /// column is added without its default, set once the function exists.
    /// Only a function this migration creates or replaces can: an existing
    /// body cannot read a column that does not exist yet (the name it
    /// mentions is something else's).
    fn default_reads_its_column(&self, table: &Table, column: &Column) -> bool {
        if column.default.is_none() || column.generated.is_some() || column.identity.is_some() {
            return false;
        }
        let key = format!("table {}", table.name);
        let Some(needs) = table.defaults_depend_on.get(&column.name) else { return false };
        let created_or_replaced =
            |function: &Function| {
                !self.current.functions.iter().any(|current| {
                    current.signature() == function.signature() && current.definition == function.definition
                })
            };
        self.desired.functions.iter().any(|function| {
            created_or_replaced(function)
                && needs.contains(&format!("function {}", function.signature()))
                && function.depends_on.contains(&key)
                && mentions(&function.definition, &quote::identifier(&column.name))
        })
    }

    /// Column and option changes of a table that exists on both sides.
    fn table_changes(&self, steps: &mut Steps, current: &Table, desired: &Table) {
        let object = format!("table {}", desired.name);
        if current.partition_key != desired.partition_key || current.partition_of != desired.partition_of {
            steps.manual(object.clone(), "its partitioning changes; change it by hand");
        }
        if current.unlogged != desired.unlogged {
            steps.manual(object, "changes between logged and unlogged (rewrites the table); change it by hand");
        }
        for column in &desired.columns {
            let Some(existing) = current.column(&column.name) else {
                self.add_column(steps, desired, column);
                continue;
            };
            column_changes(steps, current, desired, existing, column);
        }
        for column in &current.columns {
            if desired.column(&column.name).is_none() {
                steps.manual(
                    format!("column {}.{}", desired.name, quote::identifier(&column.name)),
                    "dropped; drop it by hand (loses its data)",
                );
            }
        }
        table_options(steps, current, desired);
    }

    /// `ADD COLUMN`; one whose default calls a function reading it without
    /// the default, which is set once the function exists.
    fn add_column(&self, steps: &mut Steps, desired: &Table, column: &Column) {
        let table = desired.name.sql();
        let object = format!("table {}", desired.name);
        let name = quote::identifier(&column.name);
        let set_later = self.default_reads_its_column(desired, column);
        let added = if set_later { Column { default: None, ..column.clone() } } else { column.clone() };
        steps.add_changing(
            Subject { object: object.clone(), adds: Some(Added::Part(name.clone())) },
            Phase::AlterTable,
            format!("ALTER TABLE {table} ADD COLUMN {};", column_definition(&added)),
            format!("ALTER TABLE {table} DROP COLUMN {name};"),
        );
        if let (true, Some(default)) = (set_later, &column.default) {
            steps.add_changing(
                Subject::new(object),
                Phase::AlterTable,
                format!("ALTER TABLE {table} ALTER COLUMN {name} SET DEFAULT {default};"),
                format!("ALTER TABLE {table} ALTER COLUMN {name} DROP DEFAULT;"),
            );
            steps.note(format!(
                "column {}.{}: its default calls a function reading the column, so it is set once the function \
                 exists: rows the table has get NULL{}",
                desired.name,
                column.name,
                if column.not_null { " (and NOT NULL fails when it has rows)" } else { "" }
            ));
        } else if column.not_null && column.default.is_none() && column.identity.is_none() && column.generated.is_none()
        {
            steps.note(format!(
                "column {}.{}: NOT NULL without a default fails when the table has rows; add a default or fill it first",
                desired.name, column.name
            ));
        }
    }

    /// The keys of the constraints of tables on both sides that are
    /// dropped (and maybe added again): what depends on them goes first.
    fn dropped_constraints(&self) -> BTreeSet<String> {
        let later = self.later_files();
        let mut dropped = BTreeSet::new();
        for current in &self.current.tables {
            let Some(desired) = self.desired.table(&current.name) else { continue };
            for constraint in &current.constraints {
                if !desired.constraints.contains(constraint) || later.rebuilds(desired, constraint) {
                    dropped.insert(constraint_key(&current.name, &constraint.name));
                }
            }
        }
        dropped
    }

    /// Views and functions (keys) dropped and recreated: changed views,
    /// views whose table has a column changing type, views and functions
    /// (a `BEGIN ATOMIC` body) depending on a constraint that is dropped
    /// (a view grouping by a primary key), and the views and functions
    /// depending on those. Not views `blocked` by a change left to a
    /// person, nor functions something else uses (a column default, a
    /// check, a domain), which are left to a person.
    fn objects_to_rebuild(&self, steps: &mut Steps, blocked: &BTreeSet<String>) -> BTreeSet<String> {
        let mut rebuilt = self.views_to_rebuild();
        let dropped_constraints = self.dropped_constraints();
        let function_key = |function: &Function| format!("function {}", function.signature());
        let views = self.current.views.iter().map(|view| (view_key(view), &view.depends_on));
        let functions = self.current.functions.iter().map(|function| (function_key(function), &function.depends_on));
        let objects: Vec<(String, &Vec<String>)> = views.chain(functions).collect();
        loop {
            let before = rebuilt.len();
            for (key, depends_on) in &objects {
                if depends_on
                    .iter()
                    .any(|dependency| rebuilt.contains(dependency) || dropped_constraints.contains(dependency))
                {
                    rebuilt.insert(key.clone());
                }
            }
            if rebuilt.len() == before {
                break;
            }
        }
        for function in &self.current.functions {
            let key = function_key(function);
            if !rebuilt.contains(&key) {
                continue;
            }
            let users: Vec<String> = self
                .used_by(&key)
                .into_iter()
                .filter(|user| !rebuilt.contains(user) && !blocked.contains(user))
                .collect();
            if !users.is_empty() {
                steps.manual(
                    key.clone(),
                    format!(
                        "depends on what is dropped and recreated here, and {} use it: drop it before and create it \
                         after by hand",
                        users.join(", ")
                    ),
                );
                rebuilt.remove(&key);
            }
        }
        rebuilt.difference(blocked).cloned().collect()
    }

    /// Views dropped and recreated: changed ones, ones whose table has a
    /// column changing type, and everything that depends on those.
    fn views_to_rebuild(&self) -> BTreeSet<String> {
        let mut rebuilt: BTreeSet<String> = BTreeSet::new();
        for view in &self.current.views {
            let key = view_key(view);
            let changed = match self.desired.views.iter().find(|desired| view_key(desired) == key) {
                None => true,
                Some(desired) => desired.definition != view.definition || desired.options != view.options,
            };
            let table_changes_type = view.depends_on.iter().any(|dependency| {
                self.current.tables.iter().any(|table| {
                    format!("table {}", table.name) == *dependency
                        && self.desired.table(&table.name).is_some_and(|desired| {
                            table.columns.iter().any(|column| {
                                desired.column(&column.name).is_some_and(|other| other.data_type != column.data_type)
                            })
                        })
                })
            });
            if changed || table_changes_type {
                rebuilt.insert(key);
            }
        }
        // Dependents of rebuilt views, until nothing changes.
        loop {
            let before = rebuilt.len();
            for view in &self.current.views {
                if view.depends_on.iter().any(|dependency| rebuilt.contains(dependency)) {
                    rebuilt.insert(view_key(view));
                }
            }
            if rebuilt.len() == before {
                return rebuilt;
            }
        }
    }

    /// Tables with a column whose type or collation changes by hand.
    fn tables_changing_by_hand(&self) -> BTreeSet<String> {
        self.current
            .tables
            .iter()
            .filter(|table| {
                self.desired.table(&table.name).is_some_and(|desired| {
                    table.columns.iter().any(|column| {
                        desired.column(&column.name).is_some_and(|other| {
                            (other.data_type != column.data_type
                                && !is_safe_widening(&column.data_type, &other.data_type))
                                || other.collation != column.collation
                        })
                    })
                })
            })
            .map(|table| format!("table {}", table.name))
            .collect()
    }

    /// Views (on either side) on a table whose column changes by hand, and
    /// everything depending on them: PostgreSQL refuses the change while
    /// they exist, and their new definitions may need it, so they are left
    /// to the person making the change.
    fn views_blocked_by_manual_changes(&self) -> BTreeSet<String> {
        let tables = self.tables_changing_by_hand();
        let mut blocked = BTreeSet::new();
        if tables.is_empty() {
            return blocked;
        }
        let views = || self.current.views.iter().chain(&self.desired.views);
        loop {
            let before = blocked.len();
            for view in views() {
                if view.depends_on.iter().any(|dependency| tables.contains(dependency) || blocked.contains(dependency))
                {
                    blocked.insert(view_key(view));
                }
            }
            if blocked.len() == before {
                return blocked;
            }
        }
    }

    fn views(&self, steps: &mut Steps, rebuilt: &BTreeSet<String>, blocked: &BTreeSet<String>) {
        for key in blocked {
            steps.manual(
                key.clone(),
                "uses a column whose type changes by hand: drop it before that change and create it (if kept) after",
            );
        }
        // Dropped dependents first: the reverse of the creation order.
        let current_order = render::creation_keys(self.current);
        for key in current_order.iter().rev().filter(|key| rebuilt.contains(*key)) {
            if let Some(view) = self.current.views.iter().find(|view| view_key(view) == *key) {
                let original = self.original.views.iter().find(|view| view_key(view) == *key).unwrap_or(view);
                steps.add(Phase::DropView, drop_view(view), create_view_with_parts(original));
            } else if let Some(function) =
                self.current.functions.iter().find(|function| format!("function {}", function.signature()) == *key)
            {
                steps.add(
                    Phase::DropView,
                    render::drop_routine(function),
                    statement_text(&self.original_definition(function)),
                );
                steps.function_bodies = true;
            }
        }
        let desired_order = render::creation_keys(self.desired);
        let mut created_empty: BTreeSet<String> = BTreeSet::new();
        for key in desired_order.iter().filter(|key| !blocked.contains(*key)) {
            if rebuilt.contains(key)
                && let Some(function) =
                    self.desired.functions.iter().find(|function| format!("function {}", function.signature()) == *key)
                && let Some(create) = render::create_statement(self.desired, key)
            {
                steps.creates.push(Creation::new(key.clone(), create, render::drop_routine(function)));
                continue;
            }
            let Some(view) = self.desired.views.iter().find(|view| view_key(view) == *key) else { continue };
            let existed = self.current.views.iter().any(|current| view_key(current) == *key);
            if !existed || rebuilt.contains(key) {
                if view.materialized {
                    created_empty.insert(key.clone());
                }
                steps.creates.push(Creation::new(key.clone(), create_empty_view_with_parts(view), drop_view(view)));
            } else if let Some(current) = self.current.views.iter().find(|current| view_key(current) == *key) {
                // Kept: only its indexes, replica identity and triggers may
                // change (whether it holds rows is data, which a migration
                // leaves alone).
                let original = self.original.views.iter().find(|view| view_key(view) == *key).unwrap_or(current);
                StatementChanges {
                    relation: &view.name,
                    current: &current.indexes,
                    original: &original.indexes,
                    desired: &view.indexes,
                    kind: IndexOrTrigger::Index { partitioned: false, concurrently: false },
                }
                .diff(steps);
                // A rebuilt index is no longer the identity.
                let identity_index_rebuilt = match &view.replica_identity {
                    Some(super::ReplicaIdentity::Index { name }) => {
                        let index = |view: &View| view.indexes.iter().find(|index| &index.name == name).cloned();
                        index(current) != index(view)
                    }
                    _ => false,
                };
                if current.replica_identity != view.replica_identity || identity_index_rebuilt {
                    if current.replica_identity.is_some() {
                        steps.add(
                            Phase::ResetReplicaIdentity,
                            render::set_replica_identity(&view.name, None),
                            render::set_replica_identity(&original.name, original.replica_identity.as_ref()),
                        );
                    }
                    if let Some(identity) = &view.replica_identity {
                        steps.add(
                            Phase::ReplicaIdentity,
                            render::set_replica_identity(&view.name, Some(identity)),
                            render::set_replica_identity(&view.name, None),
                        );
                    }
                }
                StatementChanges {
                    relation: &view.name,
                    current: &current.triggers,
                    original: &original.triggers,
                    desired: &view.triggers,
                    kind: IndexOrTrigger::Trigger,
                }
                .diff(steps);
            }
        }
        // What holds no rows in the database (as built) stays so: filling
        // a materialized view reading it would fail.
        let unfilled: BTreeSet<String> = self
            .current
            .views
            .iter()
            .filter(|view| view.materialized && !view.populated)
            .map(view_key)
            .filter(|key| !created_empty.contains(key))
            .collect();
        let refreshes = render::refreshes(self.desired, &created_empty, &unfilled);
        for refresh in refreshes.statements {
            steps.add(Phase::RefreshMaterializedView, refresh, "");
        }
        for key in refreshes.left_empty {
            steps.note(format!(
                "{key}: created WITH NO DATA, since a materialized view it reads holds no rows here; refresh it once \
                 that one does"
            ));
        }
    }

    fn unsupported(&self, steps: &mut Steps) {
        for object in &self.desired.unsupported {
            if !self.current.unsupported.contains(object) {
                steps.manual(object.to_string(), "added; the schema model cannot describe it, write it by hand");
            }
        }
        for object in &self.current.unsupported {
            if !self.desired.unsupported.contains(object) {
                steps.manual(object.to_string(), "dropped; the schema model cannot describe it, drop it by hand");
            }
        }
    }
}

/// A routine's definition up to its body: its name, parameters (with names
/// and defaults) and result, which `CREATE OR REPLACE` cannot change.
fn header(function: &Function) -> Vec<&str> {
    function
        .definition
        .lines()
        .take_while(|line| {
            let line = line.trim_start();
            !(line.starts_with("AS ") || line.starts_with("BEGIN") || line.starts_with("LANGUAGE"))
        })
        .collect()
}

/// Whether `index` (a `pg_get_indexdef` text) is unique.
fn is_unique_index(index: &NamedStatement) -> bool {
    index.definition.starts_with("CREATE UNIQUE INDEX")
}

/// A function's `CREATE OR REPLACE` text as one statement.
fn statement_text(definition: &str) -> String {
    let mut text = definition.trim_end().to_owned();
    if !text.ends_with(';') {
        text.push(';');
    }
    text
}

/// Whether `to` keeps every label of `from` in its order, so `from` becomes
/// `to` by adding labels in place.
fn adds_labels_only(from: &[String], to: &[String]) -> bool {
    let mut kept = to.iter().filter(|label| from.contains(label));
    from.iter().all(|label| kept.next() == Some(label)) && kept.next().is_none()
}

/// `ALTER TYPE ... ADD VALUE` for each label of `to` that `from` lacks,
/// placed next to a label that exists by then.
fn label_additions(name: &QualifiedName, from: &[String], to: &[String]) -> Vec<String> {
    let mut statements = Vec::new();
    for (position, label) in to.iter().enumerate() {
        if from.contains(label) {
            continue;
        }
        // Every earlier label exists by now (old, or added before).
        let placement = match position.checked_sub(1).and_then(|previous| to.get(previous)) {
            Some(previous) => format!(" AFTER {}", quote::literal(previous)),
            None => to
                .iter()
                .skip(1)
                .find(|next| from.contains(next))
                .map(|next| format!(" BEFORE {}", quote::literal(next)))
                .unwrap_or_default(),
        };
        statements.push(format!("ALTER TYPE {} ADD VALUE {}{placement};", name.sql(), quote::literal(label)));
    }
    statements
}

/// What uses an enum on one table in a way that blocks rebuilding it:
/// dropped before the columns move to the new type, created again after.
#[derive(Default)]
struct EnumDependents<'schema> {
    policies: Vec<&'schema super::Policy>,
    triggers: Vec<&'schema NamedStatement>,
    constraints: Vec<&'schema super::Constraint>,
    indexes: Vec<&'schema NamedStatement>,
    /// Columns of another type whose default mentions the enum.
    defaults: Vec<&'schema Column>,
}

impl EnumDependents<'_> {
    fn is_empty(&self) -> bool {
        self.policies.is_empty()
            && self.triggers.is_empty()
            && self.constraints.is_empty()
            && self.indexes.is_empty()
            && self.defaults.is_empty()
    }
}

/// SQL turning enum `name` into one with `labels`, in `schema` (the schema
/// the database has, apart from the enum's labels, less what `later`
/// files of the migration add): what uses the type in a way that blocks
/// changing a column's type is dropped, the columns move to a new type
/// through text, the old type is dropped, and what was dropped is created
/// again. Rows holding a label `labels` lacks make it fail. An error says
/// why it cannot be generated.
fn recreate_enum(
    schema: &DatabaseSchema,
    name: &QualifiedName,
    labels: &[String],
    later: Option<&LaterFiles<'_>>,
) -> Result<String, String> {
    let key = format!("enum {name}");
    let mut users: Vec<String> = Vec::new();
    users.extend(
        schema.domains.iter().filter(|item| item.depends_on.contains(&key)).map(|item| format!("domain {}", item.name)),
    );
    users.extend(
        schema
            .composite_types
            .iter()
            .filter(|item| item.depends_on.contains(&key))
            .map(|item| format!("type {}", item.name)),
    );
    users.extend(
        schema
            .functions
            .iter()
            .filter(|item| item.depends_on.contains(&key))
            .map(|item| format!("function {}", item.signature())),
    );
    let type_sql = name.sql();
    // As the server printed it: an older one does not quote a name that
    // became a keyword later.
    let printed = format!(
        "{}.{}",
        quote::identifier_ignoring_keywords(&name.schema),
        quote::identifier_ignoring_keywords(&name.name)
    );
    let uses_type = |column: &Column| {
        let element = column.data_type.strip_suffix("[]").unwrap_or(&column.data_type);
        element == type_sql || element == printed
    };
    let mentions = |definition: &str| mentions(definition, &name.name);
    let enum_columns = |table: &Table| -> BTreeSet<String> {
        table.columns.iter().filter(|column| uses_type(column)).map(|column| column.name.clone()).collect()
    };
    // A foreign key between columns of the type cannot stay while its two
    // sides change type one after the other.
    let joins_enum_columns = |table: &Table, constraint: &super::Constraint| -> bool {
        match foreign_key(&constraint.definition) {
            Some(key) => {
                let local = enum_columns(table);
                key.columns.iter().any(|column| local.contains(column))
                    || schema.table(&key.table).is_some_and(|referenced| {
                        let remote = enum_columns(referenced);
                        key.referenced.iter().any(|column| remote.contains(column))
                    })
            }
            None => true,
        }
    };
    let added_later_index =
        |table: &Table, index: &NamedStatement| later.is_some_and(|later| later.adds_index(table, index));
    let added_later_constraint = |table: &Table, constraint: &super::Constraint| {
        later.is_some_and(|later| later.adds_constraint(table, constraint))
    };
    // Tables with a column of the type: a policy elsewhere may read them in
    // a subquery, and a function body may depend on them.
    let enum_tables: Vec<&Table> = schema.tables.iter().filter(|table| table.columns.iter().any(&uses_type)).collect();
    let reads_enum_table = |expression: &str| {
        mentions(expression) || enum_tables.iter().any(|table| self::mentions(expression, &table.name.name))
    };
    users.extend(
        schema
            .functions
            .iter()
            .filter(|function| {
                enum_tables.iter().any(|table| function.depends_on.contains(&format!("table {}", table.name)))
            })
            .map(|function| format!("function {}", function.signature())),
    );
    let mut tables: Vec<(&Table, EnumDependents<'_>)> = Vec::new();
    for table in &schema.tables {
        let has_column = table.columns.iter().any(&uses_type);
        let mut dependents = EnumDependents::default();
        for policy in &table.policies {
            let expressions = policy.using.iter().chain(&policy.with_check);
            if has_column || expressions.into_iter().any(|expression| reads_enum_table(expression)) {
                dependents.policies.push(policy);
            }
        }
        dependents.triggers.extend(table.triggers.iter().filter(|trigger| has_column || mentions(&trigger.definition)));
        // On a table with a column of the type, a check, exclusion
        // constraint or index may compare its columns without naming the
        // type; PostgreSQL then cannot re-parse it while they change type.
        dependents.constraints.extend(table.constraints.iter().filter(|constraint| {
            let blocks = match constraint.kind {
                ConstraintKind::Check | ConstraintKind::Exclusion => has_column || mentions(&constraint.definition),
                ConstraintKind::ForeignKey => joins_enum_columns(table, constraint),
                _ => false,
            };
            blocks && !added_later_constraint(table, constraint)
        }));
        dependents.indexes.extend(
            table
                .indexes
                .iter()
                .filter(|index| (has_column || mentions(&index.definition)) && !added_later_index(table, index)),
        );
        for column in &table.columns {
            // A generated column cannot stay while a column it reads (on
            // its own table) changes type, nor name the old type.
            if column.generated.as_ref().is_some_and(|generated| has_column || mentions(&generated.expression)) {
                users.push(format!("generated column {}.{}", table.name, quote::identifier(&column.name)));
            } else if !uses_type(column) && column.default.as_deref().is_some_and(&mentions) {
                dependents.defaults.push(column);
            }
        }
        if has_column || !dependents.is_empty() {
            if table.partition_key.is_some() || table.partition_of.is_some() {
                users.push(format!("partitioned table {}", table.name));
            }
            tables.push((table, dependents));
        }
    }
    if !users.is_empty() {
        return Err(format!("{} use it; rebuild it by hand", users.join(", ")));
    }
    // A unique index dropped above may be what a foreign key (of any table)
    // needs: those foreign keys go first and come back after it.
    let rekeyed: BTreeMap<QualifiedName, Vec<Option<BTreeSet<String>>>> = tables
        .iter()
        .map(|(table, dependents)| {
            let keys: Vec<Option<BTreeSet<String>>> = dependents
                .indexes
                .iter()
                .filter(|index| is_unique_index(index))
                .map(|index| key_columns(&index.definition))
                .collect();
            (table.name.clone(), keys)
        })
        .filter(|(_, keys)| !keys.is_empty())
        .collect();
    if !rekeyed.is_empty() {
        let needs_rekeyed = |constraint: &super::Constraint| match foreign_key(&constraint.definition) {
            None => true,
            Some(key) => {
                let referenced: BTreeSet<String> = key.referenced.into_iter().collect();
                rekeyed.get(&key.table).is_some_and(|keys| {
                    keys.iter().any(|columns| columns.as_ref().is_none_or(|columns| *columns == referenced))
                })
            }
        };
        for table in &schema.tables {
            let references = |constraint: &&super::Constraint| {
                constraint.kind == ConstraintKind::ForeignKey
                    && !added_later_constraint(table, constraint)
                    && needs_rekeyed(constraint)
            };
            let needed: Vec<&super::Constraint> = table.constraints.iter().filter(references).collect();
            if needed.is_empty() {
                continue;
            }
            let position = match tables.iter().position(|(listed, _)| listed.name == table.name) {
                Some(position) => position,
                None => {
                    tables.push((table, EnumDependents::default()));
                    tables.len() - 1
                }
            };
            if let Some((_, dependents)) = tables.get_mut(position) {
                for constraint in needed {
                    if !dependents.constraints.iter().any(|listed| listed.name == constraint.name) {
                        dependents.constraints.push(constraint);
                    }
                }
            }
        }
    }
    // Views on those tables or the type, and views on them.
    let mut views: BTreeSet<String> = BTreeSet::new();
    let starts: BTreeSet<String> = tables
        .iter()
        .filter(|(table, _)| table.columns.iter().any(&uses_type))
        .map(|(table, _)| format!("table {}", table.name))
        .chain([key])
        .collect();
    loop {
        let before = views.len();
        for view in &schema.views {
            if view.depends_on.iter().any(|dependency| starts.contains(dependency) || views.contains(dependency)) {
                views.insert(view_key(view));
            }
        }
        if views.len() == before {
            break;
        }
    }
    let order = render::creation_keys(schema);
    let view_of = |key: &String| schema.views.iter().find(|view| view_key(view) == *key);
    let mut sql: Vec<String> = Vec::new();
    for view in order.iter().rev().filter(|key| views.contains(*key)).filter_map(view_of) {
        sql.push(drop_view(view));
    }
    for (table, dependents) in &tables {
        let relation = table.name.sql();
        for policy in &dependents.policies {
            sql.push(format!("DROP POLICY {} ON {relation};", quote::identifier(&policy.name)));
        }
        for trigger in &dependents.triggers {
            sql.push(format!("DROP TRIGGER {} ON {relation};", quote::identifier(&trigger.name)));
        }
    }
    // Foreign keys first: one may reference a constraint's index below.
    let foreign_keys_first = |constraint: &&&super::Constraint| constraint.kind == ConstraintKind::ForeignKey;
    for keys in [true, false] {
        for (table, dependents) in &tables {
            for constraint in dependents.constraints.iter().filter(|constraint| foreign_keys_first(constraint) == keys)
            {
                sql.push(format!(
                    "ALTER TABLE {} DROP CONSTRAINT {};",
                    table.name.sql(),
                    quote::identifier(&constraint.name)
                ));
            }
        }
    }
    for (table, dependents) in &tables {
        for index in &dependents.indexes {
            sql.push(format!("DROP INDEX {};", QualifiedName::new(table.name.schema.clone(), &index.name).sql()));
        }
        for column in &dependents.defaults {
            sql.push(format!(
                "ALTER TABLE {} ALTER COLUMN {} DROP DEFAULT;",
                table.name.sql(),
                quote::identifier(&column.name)
            ));
        }
    }
    let old = free_type_name(schema, name);
    sql.push(format!("ALTER TYPE {type_sql} RENAME TO {};", quote::identifier(&old)));
    let listed: Vec<String> = labels.iter().map(|label| quote::literal(label)).collect();
    sql.push(format!("CREATE TYPE {type_sql} AS ENUM ({});", listed.join(", ")));
    for (table, _) in &tables {
        for column in table.columns.iter().filter(|column| uses_type(column)) {
            let alter = format!("ALTER TABLE {} ALTER COLUMN {}", table.name.sql(), quote::identifier(&column.name));
            let text = if column.data_type.ends_with("[]") { "text[]" } else { "text" };
            if column.default.is_some() {
                sql.push(format!("{alter} DROP DEFAULT;"));
            }
            sql.push(format!(
                "{alter} TYPE {} USING {}::{text}::{};",
                column.data_type,
                quote::identifier(&column.name),
                column.data_type
            ));
            if let Some(default) = &column.default {
                sql.push(format!("{alter} SET DEFAULT {default};"));
            }
        }
    }
    sql.push(format!("DROP TYPE {};", QualifiedName::new(name.schema.clone(), &old).sql()));
    for (table, dependents) in &tables {
        for column in &dependents.defaults {
            if let Some(default) = &column.default {
                sql.push(format!(
                    "ALTER TABLE {} ALTER COLUMN {} SET DEFAULT {default};",
                    table.name.sql(),
                    quote::identifier(&column.name)
                ));
            }
        }
        for index in &dependents.indexes {
            sql.push(create_index(None, &index.definition));
        }
        // Dropping the index the replica identity uses leaves the table
        // without one (PostgreSQL keeps no name): set it again.
        if let Some(identity @ super::ReplicaIdentity::Index { name }) = &table.replica_identity
            && dependents.indexes.iter().any(|index| &index.name == name)
        {
            sql.push(render::set_replica_identity(&table.name, Some(identity)));
        }
    }
    for keys in [false, true] {
        for (table, dependents) in &tables {
            for constraint in dependents.constraints.iter().filter(|constraint| foreign_keys_first(constraint) == keys)
            {
                sql.push(add_constraint(table, constraint));
            }
        }
    }
    for (table, dependents) in &tables {
        for trigger in &dependents.triggers {
            sql.push(create_trigger(&table.name, trigger));
        }
        for policy in &dependents.policies {
            sql.push(create_policy(table, policy));
        }
    }
    for view in order.iter().filter(|key| views.contains(*key)).filter_map(view_of) {
        sql.push(create_view_with_parts(view));
    }
    Ok(sql.join("\n"))
}

/// A name for enum `name` while it is rebuilt: `<name>__old` (shortened to
/// fit 63 bytes at a character boundary), numbered when a type or relation
/// of its schema already has it.
fn free_type_name(schema: &DatabaseSchema, name: &QualifiedName) -> String {
    let in_schema = |other: &QualifiedName| other.schema == name.schema;
    let taken: BTreeSet<&str> = schema
        .enums
        .iter()
        .map(|item| &item.name)
        .chain(schema.domains.iter().map(|item| &item.name))
        .chain(schema.composite_types.iter().map(|item| &item.name))
        .chain(schema.sequences.iter().map(|item| &item.name))
        .chain(schema.tables.iter().map(|item| &item.name))
        .chain(schema.views.iter().map(|item| &item.name))
        .filter(|other| in_schema(other))
        .map(|other| other.name.as_str())
        .collect();
    let mut number = 0_u32;
    loop {
        let suffix = if number == 0 { "__old".to_owned() } else { format!("__old{number}") };
        let mut end = name.name.len().min(63_usize.saturating_sub(suffix.len()));
        while !name.name.is_char_boundary(end) {
            end -= 1;
        }
        let candidate = format!("{}{suffix}", name.name.get(..end).unwrap_or_default());
        if !taken.contains(candidate.as_str()) {
            return candidate;
        }
        number += 1;
    }
}

/// Attributes added at the end of a composite type are added in place;
/// other changes are left to a person.
fn composite_changes(steps: &mut Steps, current: &CompositeType, desired: &CompositeType) {
    let Some(added) = desired.attributes.strip_prefix(current.attributes.as_slice()) else {
        steps.manual(
            format!("type {}", desired.name),
            "attributes dropped, changed or reordered; change it by hand (ALTER TYPE)",
        );
        return;
    };
    for attribute in added {
        let mut definition = format!("{} {}", quote::identifier(&attribute.name), attribute.data_type);
        if let Some(collation) = &attribute.collation {
            definition.push_str(&format!(" COLLATE {collation}"));
        }
        steps.add_changing(
            Subject {
                object: format!("type {}", desired.name),
                adds: Some(Added::Part(quote::identifier(&attribute.name))),
            },
            Phase::AlterTable,
            format!("ALTER TYPE {} ADD ATTRIBUTE {definition};", desired.name.sql()),
            format!("ALTER TYPE {} DROP ATTRIBUTE {};", desired.name.sql(), quote::identifier(&attribute.name)),
        );
    }
}

fn domain_changes(steps: &mut Steps, current: &Domain, desired: &Domain) {
    let name = desired.name.sql();
    if current.base_type != desired.base_type || current.collation != desired.collation {
        steps.manual(format!("domain {}", desired.name), "its base type or collation changes; change it by hand");
        return;
    }
    if current.default != desired.default {
        let set = |default: &Option<String>| match default {
            Some(default) => format!("ALTER DOMAIN {name} SET DEFAULT {default};"),
            None => format!("ALTER DOMAIN {name} DROP DEFAULT;"),
        };
        steps.add_changing(
            Subject::new(format!("domain {}", desired.name)),
            Phase::CreateObject,
            set(&desired.default),
            set(&current.default),
        );
    }
    if current.not_null != desired.not_null {
        let set = |not_null: bool| format!("ALTER DOMAIN {name} {} NOT NULL;", if not_null { "SET" } else { "DROP" });
        steps.add(Phase::CreateObject, set(desired.not_null), set(current.not_null));
    }
    for constraint in &current.constraints {
        if !desired.constraints.contains(constraint) {
            steps.add(
                Phase::DropConstraint,
                format!("ALTER DOMAIN {name} DROP CONSTRAINT {};", quote::identifier(&constraint.name)),
                format!(
                    "ALTER DOMAIN {name} ADD CONSTRAINT {} {};",
                    quote::identifier(&constraint.name),
                    constraint.definition
                ),
            );
        }
    }
    for constraint in &desired.constraints {
        if !current.constraints.contains(constraint) {
            steps.add_changing(
                Subject::new(format!("domain {}", desired.name)),
                Phase::AddConstraint,
                format!(
                    "ALTER DOMAIN {name} ADD CONSTRAINT {} {};",
                    quote::identifier(&constraint.name),
                    constraint.definition
                ),
                format!("ALTER DOMAIN {name} DROP CONSTRAINT {};", quote::identifier(&constraint.name)),
            );
        }
    }
}

/// Storage option changes of a table that exists on both sides.
fn table_options(steps: &mut Steps, current: &Table, desired: &Table) {
    let table = desired.name.sql();
    let options = |table: &Table| -> BTreeMap<String, String> {
        table
            .options
            .iter()
            .map(|option| match option.split_once('=') {
                Some((key, value)) => (key.to_owned(), value.to_owned()),
                None => (option.clone(), String::new()),
            })
            .collect()
    };
    let (before, after) = (options(current), options(desired));
    if before != after {
        let change = |from: &BTreeMap<String, String>, to: &BTreeMap<String, String>| {
            let mut statements = Vec::new();
            let set: Vec<String> = to
                .iter()
                .filter(|(key, value)| from.get(*key) != Some(value))
                .map(|(key, value)| format!("{key}={value}"))
                .collect();
            if !set.is_empty() {
                statements.push(format!("ALTER TABLE {table} SET ({});", set.join(", ")));
            }
            let reset: Vec<&str> = from.keys().filter(|key| !to.contains_key(*key)).map(String::as_str).collect();
            if !reset.is_empty() {
                statements.push(format!("ALTER TABLE {table} RESET ({});", reset.join(", ")));
            }
            statements.join("\n")
        };
        steps.add(Phase::AlterTable, change(&before, &after), change(&after, &before));
    }
}

fn column_changes(steps: &mut Steps, current_table: &Table, table: &Table, current: &Column, desired: &Column) {
    let name = format!("ALTER TABLE {} ALTER COLUMN {}", table.name.sql(), quote::identifier(&desired.name));
    let object = format!("column {}.{}", table.name, quote::identifier(&desired.name));
    if current.data_type != desired.data_type {
        if is_safe_widening(&current.data_type, &desired.data_type) {
            steps.add(
                Phase::AlterTable,
                format!("{name} TYPE {};", desired.data_type),
                format!("{name} TYPE {};", current.data_type),
            );
            steps.note(format!("{object}: the down SQL narrows the type back, which fails for longer values"));
        } else {
            steps.manual(
                object.clone(),
                format!(
                    "type changes from {} to {} (rewrites the table or can lose data); change it by hand",
                    current.data_type, desired.data_type
                ),
            );
        }
    }
    if current.collation != desired.collation {
        steps.manual(object.clone(), "its collation changes (rebuilds its indexes); change it by hand");
    }
    match (&current.identity, &desired.identity) {
        (Some(before), Some(after)) if before != after => {
            steps.add(Phase::AlterTable, identity_alter(&name, after), identity_alter(&name, before));
        }
        (before, after) if before != after => {
            steps.manual(object.clone(), "becomes or stops being an identity column; change it by hand");
        }
        _ => {}
    }
    if current.generated != desired.generated {
        steps.manual(object.clone(), "its generated expression changes; change it by hand");
    }
    if current.default != desired.default && desired.generated.is_none() && current.generated.is_none() {
        let set = |default: &Option<String>| match default {
            Some(default) => format!("{name} SET DEFAULT {default};"),
            None => format!("{name} DROP DEFAULT;"),
        };
        steps.add_changing(
            Subject::new(format!("table {}", table.name)),
            Phase::AlterTable,
            set(&desired.default),
            set(&current.default),
        );
    }
    if current.not_null != desired.not_null && current.identity.is_none() && desired.identity.is_none() {
        let set = |not_null: bool| format!("{name} {} NOT NULL;", if not_null { "SET" } else { "DROP" });
        if desired.not_null && locks_lightly(table) {
            // SET NOT NULL scans the table under an exclusive lock, unless a
            // validated check already proves it: add one NOT VALID, validate
            // it without blocking writes, then set NOT NULL and drop it.
            let relation = table.name.sql();
            let check = quote::identifier(&steps.not_null_check_name(current_table, table, &desired.name));
            steps.add(
                Phase::AddNotValid,
                format!(
                    "ALTER TABLE {relation} ADD CONSTRAINT {check} CHECK ({} IS NOT NULL) NOT VALID;",
                    quote::identifier(&desired.name)
                ),
                format!("ALTER TABLE {relation} DROP CONSTRAINT IF EXISTS {check};"),
            );
            steps.add(
                Phase::Validate,
                format!(
                    "ALTER TABLE {relation} VALIDATE CONSTRAINT {check};\n{}\nALTER TABLE {relation} DROP CONSTRAINT {check};",
                    set(true)
                ),
                "",
            );
            // Undone with the column changes, after the down SQL drops a
            // primary key added on the column (PostgreSQL refuses `DROP NOT
            // NULL` on a primary key's column).
            steps.add_down(Phase::AlterTable, set(false));
        } else {
            steps.add(Phase::AlterTable, set(desired.not_null), set(current.not_null));
        }
        if desired.not_null {
            steps.note(format!("{object}: SET NOT NULL fails while the column holds NULLs"));
        }
    }
}

/// `ALTER COLUMN` (in `alter`) setting an identity's kind and options.
fn identity_alter(alter: &str, identity: &Identity) -> String {
    let kind = match identity.kind {
        IdentityKind::Always => "ALWAYS",
        IdentityKind::ByDefault => "BY DEFAULT",
    };
    let options = &identity.options;
    format!(
        "{alter} SET GENERATED {kind} SET INCREMENT BY {} SET MINVALUE {} SET MAXVALUE {} SET START WITH {} SET CACHE {} SET {};",
        options.increment,
        options.min_value,
        options.max_value,
        options.start,
        options.cache,
        if options.cycle { "CYCLE" } else { "NO CYCLE" }
    )
}

#[derive(Clone, Copy)]
enum IndexOrTrigger {
    /// `concurrently`: new indexes are built concurrently, each in a file
    /// of its own (an existing table that is not partitioned).
    Index {
        partitioned: bool,
        concurrently: bool,
    },
    Trigger,
}

/// An index definition (`CREATE [UNIQUE] INDEX name ON ...`) built
/// concurrently. A `'...'` string holding a backslash is written as
/// `E'...'`: such a statement runs outside a transaction, and the runner
/// refuses it otherwise, since where it ends depends on
/// `standard_conforming_strings`.
fn concurrent_index(definition: &str) -> String {
    let definition = &escape_strings_with_backslashes(definition);
    let concurrent = if let Some(rest) = definition.strip_prefix("CREATE UNIQUE INDEX ") {
        format!("CREATE UNIQUE INDEX CONCURRENTLY {rest}")
    } else if let Some(rest) = definition.strip_prefix("CREATE INDEX ") {
        format!("CREATE INDEX CONCURRENTLY {rest}")
    } else {
        definition.to_owned()
    };
    create_index(None, &concurrent)
}

/// `definition` (as PostgreSQL prints it, with `standard_conforming_strings`
/// on: `'...'` strings with quotes doubled, `"..."` names) with each
/// `'...'` string that holds a backslash written as the same string in
/// `E'...'` form (backslashes doubled), which reads the same whatever the
/// setting.
fn escape_strings_with_backslashes(definition: &str) -> String {
    let mut result = String::with_capacity(definition.len());
    let mut characters = definition.chars().peekable();
    let mut previous: Option<char> = None;
    while let Some(character) = characters.next() {
        match character {
            '"' => {
                result.push(character);
                while let Some(inside) = characters.next() {
                    result.push(inside);
                    if inside == '"' {
                        match characters.next_if_eq(&'"') {
                            Some(doubled) => result.push(doubled),
                            None => break,
                        }
                    }
                }
            }
            '\'' => {
                let mut content = String::new();
                while let Some(inside) = characters.next() {
                    if inside == '\'' {
                        match characters.next_if_eq(&'\'') {
                            Some(_) => content.push_str("''"),
                            None => break,
                        }
                    } else {
                        content.push(inside);
                    }
                }
                // A prefixed string (`B'...'`) is left as it is.
                let prefixed =
                    previous.is_some_and(|before| before.is_alphanumeric() || before == '_' || before == '&');
                if content.contains('\\') && !prefixed {
                    result.push_str("E'");
                    result.push_str(&content.replace('\\', "\\\\"));
                } else {
                    result.push('\'');
                    result.push_str(&content);
                }
                result.push('\'');
                previous = Some('\'');
                continue;
            }
            _ => result.push(character),
        }
        previous = result.chars().next_back();
    }
    result
}

/// Whether changes to `table` (existing on both sides) avoid long locks:
/// indexes built concurrently, constraints validated after they are added.
/// Not for partitioned tables and partitions, where PostgreSQL does not
/// allow it.
fn locks_lightly(table: &Table) -> bool {
    table.partition_key.is_none() && table.partition_of.is_none()
}

/// What the files after the main one add (see [`Phase::CreateIndexConcurrently`],
/// [`Phase::AddNotValid`]): the enum rebuild at the end of the main file
/// does not find it yet, and foreign keys wait for the indexes built there.
struct LaterFiles<'schema> {
    current: &'schema DatabaseSchema,
    desired: &'schema DatabaseSchema,
    /// Tables getting a unique index built concurrently: foreign keys to
    /// them are added after it.
    late_references: BTreeSet<QualifiedName>,
    /// The primary keys, unique constraints and unique indexes each table
    /// loses, as [`key_columns`] reads them: a foreign key needs its
    /// referenced key throughout, so foreign keys that may use one are
    /// dropped first and added again after.
    dropped_keys: BTreeMap<QualifiedName, Vec<Option<BTreeSet<String>>>>,
}

impl<'schema> LaterFiles<'schema> {
    fn new(current: &'schema DatabaseSchema, desired: &'schema DatabaseSchema) -> Self {
        let late_references = desired
            .tables
            .iter()
            .filter(|table| {
                current.table(&table.name).is_some_and(|before| {
                    locks_lightly(table)
                        && table.indexes.iter().any(|index| {
                            index.definition.starts_with("CREATE UNIQUE INDEX ")
                                && !before.indexes.iter().any(|existing| existing.name == index.name)
                        })
                })
            })
            .map(|table| table.name.clone())
            .collect();
        let mut dropped_keys: BTreeMap<QualifiedName, Vec<Option<BTreeSet<String>>>> = BTreeMap::new();
        for before in &current.tables {
            let Some(after) = desired.table(&before.name) else { continue };
            let constraints = before.constraints.iter().filter(|constraint| {
                matches!(constraint.kind, ConstraintKind::PrimaryKey | ConstraintKind::Unique)
                    && !after.constraints.contains(constraint)
            });
            let indexes =
                before.indexes.iter().filter(|index| is_unique_index(index) && !after.indexes.contains(index));
            let keys: Vec<Option<BTreeSet<String>>> = constraints
                .map(|constraint| key_columns(&constraint.definition))
                .chain(indexes.map(|index| key_columns(&index.definition)))
                .collect();
            if !keys.is_empty() {
                dropped_keys.insert(before.name.clone(), keys);
            }
        }
        LaterFiles { current, desired, late_references, dropped_keys }
    }

    /// Whether `constraint` is a foreign key that may use a key dropped
    /// here (one this cannot read may use any).
    fn needs_dropped_key(&self, constraint: &super::Constraint) -> bool {
        if constraint.kind != ConstraintKind::ForeignKey || self.dropped_keys.is_empty() {
            return false;
        }
        let Some(key) = foreign_key(&constraint.definition) else { return true };
        let referenced: BTreeSet<String> = key.referenced.into_iter().collect();
        self.dropped_keys.get(&key.table).is_some_and(|keys| {
            keys.iter().any(|columns| columns.as_ref().is_none_or(|columns| *columns == referenced))
        })
    }

    /// Whether foreign key `constraint` of `table`, on both sides, is
    /// dropped and added again around a key it needs.
    fn rebuilds(&self, table: &Table, constraint: &super::Constraint) -> bool {
        self.current.table(&table.name).is_some_and(|before| before.constraints.contains(constraint))
            && self.desired.table(&table.name).is_some_and(|after| after.constraints.contains(constraint))
            && self.needs_dropped_key(constraint)
    }

    /// Whether `index` of `table` is new on an existing table, built
    /// concurrently after the main file.
    fn adds_index(&self, table: &Table, index: &NamedStatement) -> bool {
        self.current.table(&table.name).is_some_and(|before| {
            locks_lightly(table) && !before.indexes.iter().any(|existing| existing.name == index.name)
        })
    }

    /// Whether `constraint` of `table` is added after the main file: checks
    /// and foreign keys new on an existing table, or foreign keys dropped
    /// and added again around a key they need (validated there), and
    /// foreign keys to a table whose unique index is built concurrently.
    fn adds_constraint(&self, table: &Table, constraint: &super::Constraint) -> bool {
        let Some(before) = self.current.table(&table.name) else { return self.references_late(constraint) };
        (!before.constraints.contains(constraint) || self.rebuilds(table, constraint))
            && (self.validated_later(table, constraint) || self.references_late(constraint))
    }

    /// Whether a constraint new on existing `table` is added `NOT VALID`
    /// and validated in a later file.
    fn validated_later(&self, table: &Table, constraint: &super::Constraint) -> bool {
        self.current.table(&table.name).is_some()
            && locks_lightly(table)
            && matches!(constraint.kind, ConstraintKind::Check | ConstraintKind::ForeignKey)
            && !constraint.definition.ends_with("NOT VALID")
    }

    /// Whether `constraint` is a foreign key to a table whose unique index
    /// is built concurrently.
    fn references_late(&self, constraint: &super::Constraint) -> bool {
        constraint.kind == ConstraintKind::ForeignKey
            && !self.late_references.is_empty()
            // A definition this cannot read may need such an index.
            && foreign_key(&constraint.definition).is_none_or(|key| self.late_references.contains(&key.table))
    }
}

/// A foreign key's columns and what it references, read from its
/// definition (`FOREIGN KEY (a, b) REFERENCES s.t(x, y) ...`, as
/// `pg_get_constraintdef` prints it with `search_path` `pg_catalog`).
struct ForeignKey {
    columns: Vec<String>,
    table: QualifiedName,
    referenced: Vec<String>,
}

fn foreign_key(definition: &str) -> Option<ForeignKey> {
    let mut reader = DefinitionReader::new(definition.strip_prefix("FOREIGN KEY")?);
    let columns = reader.list()?;
    reader.word("REFERENCES")?;
    let schema = reader.identifier()?;
    reader.symbol('.')?;
    let table = QualifiedName::new(schema, reader.identifier()?);
    let referenced = reader.list()?;
    Some(ForeignKey { columns, table, referenced })
}

/// The columns a foreign key can reference through `key`: `Some` for a
/// primary key, unique constraint or unique index over plain columns
/// (empty when it cannot back one: a partial index), `None` when this
/// cannot read it (an expression, an operator class), so it may.
fn key_columns(key: &str) -> Option<BTreeSet<String>> {
    let list = if let Some(rest) = key.strip_prefix("PRIMARY KEY") {
        DefinitionReader::new(rest).list()?
    } else if let Some(rest) = key.strip_prefix("UNIQUE") {
        let rest = rest.strip_prefix(" NULLS NOT DISTINCT").unwrap_or(rest);
        DefinitionReader::new(rest).list()?
    } else {
        // `<index> ON [ONLY] <schema>.<table> USING <method> (<columns>) ...`
        let rest = key.strip_prefix("CREATE UNIQUE INDEX")?;
        let mut reader = DefinitionReader::new(rest);
        reader.identifier()?;
        reader.word("ON")?;
        reader.skip_spaces();
        if reader.text().starts_with("ONLY ") {
            reader.word("ONLY")?;
        }
        reader.identifier()?;
        reader.symbol('.')?;
        reader.identifier()?;
        reader.word("USING")?;
        reader.identifier()?;
        let columns = reader.list()?;
        if reader.text().contains(" WHERE ") {
            // A partial index cannot back a foreign key.
            return Some(BTreeSet::new());
        }
        columns
    };
    Some(list.into_iter().collect())
}

/// Reads names from a definition as PostgreSQL prints it.
struct DefinitionReader<'text> {
    characters: std::iter::Peekable<std::str::Chars<'text>>,
}

impl<'text> DefinitionReader<'text> {
    fn new(text: &'text str) -> Self {
        DefinitionReader { characters: text.chars().peekable() }
    }

    /// What is left to read.
    fn text(&self) -> String {
        self.characters.clone().collect()
    }

    fn skip_spaces(&mut self) {
        while self.characters.next_if(|character| *character == ' ').is_some() {}
    }

    fn word(&mut self, word: &str) -> Option<()> {
        self.skip_spaces();
        for expected in word.chars() {
            self.characters.next_if_eq(&expected)?;
        }
        Some(())
    }

    fn symbol(&mut self, symbol: char) -> Option<()> {
        self.characters.next_if_eq(&symbol).map(|_| ())
    }

    fn identifier(&mut self) -> Option<String> {
        self.skip_spaces();
        let mut name = String::new();
        if self.characters.next_if_eq(&'"').is_some() {
            loop {
                match self.characters.next()? {
                    '"' if self.characters.next_if_eq(&'"').is_some() => name.push('"'),
                    '"' => break,
                    character => name.push(character),
                }
            }
        } else {
            while let Some(character) = self.characters.next_if(|character| {
                character.is_alphanumeric() || *character == '_' || *character == '$' || !character.is_ascii()
            }) {
                name.push(character);
            }
        }
        (!name.is_empty()).then_some(name)
    }

    /// `(a, "B", c)`: plain names only.
    fn list(&mut self) -> Option<Vec<String>> {
        self.skip_spaces();
        self.symbol('(')?;
        let mut names = Vec::new();
        loop {
            names.push(self.identifier()?);
            self.skip_spaces();
            match self.characters.next()? {
                ',' => {}
                ')' => return Some(names),
                _ => return None,
            }
        }
    }
}

/// Indexes or triggers of a relation that exists on both sides: changed
/// on `current` (renames applied), recreated by the down SQL as in
/// `original`.
struct StatementChanges<'parts> {
    relation: &'parts QualifiedName,
    current: &'parts [NamedStatement],
    original: &'parts [NamedStatement],
    desired: &'parts [NamedStatement],
    kind: IndexOrTrigger,
}

impl StatementChanges<'_> {
    fn diff(&self, steps: &mut Steps) {
        self.diff_rebuilding(steps, false);
    }

    /// With `rebuild_all`, every statement is dropped and recreated.
    fn diff_rebuilding(&self, steps: &mut Steps, rebuild_all: bool) {
        let StatementChanges { relation, current, original, desired, kind } = *self;
        let originals = by_name(original);
        let (before, after) = (by_name(current), by_name(desired));
        let drop = |name: &str| match kind {
            IndexOrTrigger::Index { .. } => {
                format!("DROP INDEX {};", QualifiedName::new(relation.schema.clone(), name).sql())
            }
            IndexOrTrigger::Trigger => format!("DROP TRIGGER {} ON {};", quote::identifier(name), relation.sql()),
        };
        let create = |statement: &NamedStatement| match kind {
            IndexOrTrigger::Index { partitioned, .. } => {
                create_index(partitioned.then_some(relation), &statement.definition)
            }
            IndexOrTrigger::Trigger => create_trigger(relation, statement),
        };
        let concurrently = matches!(kind, IndexOrTrigger::Index { concurrently: true, .. });
        let (drop_phase, create_phase) = match kind {
            IndexOrTrigger::Index { .. } => (Phase::DropIndex, Phase::CreateIndex),
            IndexOrTrigger::Trigger => (Phase::DropTrigger, Phase::CreateTrigger),
        };
        for (name, definition) in &before {
            if rebuild_all || after.get(name) != Some(definition) {
                steps.add(drop_phase, drop(name), create(originals.get(name).unwrap_or(definition)));
            }
        }
        for (name, definition) in &after {
            if concurrently && !before.contains_key(name) {
                // New, not rebuilt: nothing goes without it while it builds.
                steps.add(Phase::CreateIndexConcurrently, concurrent_index(&definition.definition), drop(name));
            } else if (rebuild_all && before.contains_key(name)) || before.get(name) != Some(definition) {
                steps.add(create_phase, create(definition), drop(name));
            }
        }
    }
}

/// Constraints, indexes, triggers, row-level security and policies of a
/// table: changed on `current` (renames applied; `None` for a new table),
/// recreated by the down SQL as in `original`.
struct TableParts<'parts> {
    current: Option<&'parts Table>,
    original: Option<&'parts Table>,
    desired: &'parts Table,
    /// Drop and recreate its policies and triggers (a column changes type).
    rebuild_dependents: bool,
    /// Drop and recreate its policies (one reads a view rebuilt here).
    rebuild_policies: bool,
    /// What the files after the main one add.
    later: &'parts LaterFiles<'parts>,
}

impl TableParts<'_> {
    fn diff(&self, steps: &mut Steps) {
        let desired = self.desired;
        let empty = Table {
            name: desired.name.clone(),
            unlogged: false,
            partition_key: None,
            partition_of: None,
            columns: Vec::new(),
            constraints: Vec::new(),
            indexes: Vec::new(),
            triggers: Vec::new(),
            replica_identity: None,
            row_security: None,
            policies: Vec::new(),
            options: Vec::new(),
            depends_on: Vec::new(),
            defaults_depend_on: BTreeMap::new(),
            constraints_depend_on: BTreeMap::new(),
            own_depends_on: Vec::new(),
            parts_depend_on: Vec::new(),
        };
        let current = self.current.unwrap_or(&empty);
        let original = self.original.unwrap_or(current);
        let table = desired.name.sql();
        let rebuilt = |constraint: &super::Constraint| self.later.rebuilds(desired, constraint);
        for constraint in &current.constraints {
            if !desired.constraints.contains(constraint) || rebuilt(constraint) {
                let phase = if constraint.kind == ConstraintKind::ForeignKey {
                    Phase::DropForeignKey
                } else {
                    Phase::DropConstraint
                };
                let restored =
                    original.constraints.iter().find(|item| item.name == constraint.name).unwrap_or(constraint);
                steps.add(
                    phase,
                    format!("ALTER TABLE {table} DROP CONSTRAINT {};", quote::identifier(&constraint.name)),
                    add_constraint(original, restored),
                );
            }
        }
        for constraint in &desired.constraints {
            // A new table's CREATE statement has its constraints other than
            // foreign keys.
            let created_with_table = self.current.is_none() && constraint.kind != ConstraintKind::ForeignKey;
            if !created_with_table && (!current.constraints.contains(constraint) || rebuilt(constraint)) {
                let drop = format!("ALTER TABLE {table} DROP CONSTRAINT {};", quote::identifier(&constraint.name));
                if self.later.adds_constraint(desired, constraint) && self.later.validated_later(desired, constraint) {
                    // Added without checking the rows (a brief lock), then
                    // validated in a later file without blocking writes.
                    let added = add_constraint(desired, constraint);
                    let added = format!("{} NOT VALID;", added.trim_end_matches(';'));
                    steps.add(Phase::AddNotValid, added, drop);
                    steps.add(
                        Phase::Validate,
                        format!("ALTER TABLE {table} VALIDATE CONSTRAINT {};", quote::identifier(&constraint.name)),
                        "",
                    );
                } else if self.later.adds_constraint(desired, constraint) {
                    // A foreign key to a unique index built concurrently: after it.
                    steps.add(Phase::AddNotValid, add_constraint(desired, constraint), drop);
                } else {
                    let phase = if constraint.kind == ConstraintKind::ForeignKey {
                        Phase::AddForeignKey
                    } else {
                        Phase::AddConstraint
                    };
                    let subject = Subject {
                        object: format!("table {}", desired.name),
                        adds: Some(Added::Constraint(constraint_key(&desired.name, &constraint.name))),
                    };
                    steps.add_changing(subject, phase, add_constraint(desired, constraint), drop);
                }
            }
        }
        StatementChanges {
            relation: &desired.name,
            current: &current.indexes,
            original: &original.indexes,
            desired: &desired.indexes,
            kind: IndexOrTrigger::Index {
                partitioned: desired.partition_key.is_some(),
                concurrently: self.current.is_some() && locks_lightly(desired),
            },
        }
        .diff(steps);
        StatementChanges {
            relation: &desired.name,
            current: &current.triggers,
            original: &original.triggers,
            desired: &desired.triggers,
            kind: IndexOrTrigger::Trigger,
        }
        .diff_rebuilding(steps, self.rebuild_dependents);
        if current.row_security != desired.row_security {
            let statements = |security: Option<super::RowSecurity>| match security {
                None => vec![
                    format!("ALTER TABLE {table} NO FORCE ROW LEVEL SECURITY;"),
                    format!("ALTER TABLE {table} DISABLE ROW LEVEL SECURITY;"),
                ],
                Some(security) => vec![
                    format!(
                        "ALTER TABLE {table} {} ROW LEVEL SECURITY;",
                        if security.enabled { "ENABLE" } else { "DISABLE" }
                    ),
                    format!(
                        "ALTER TABLE {table} {}FORCE ROW LEVEL SECURITY;",
                        if security.forced { "" } else { "NO " }
                    ),
                ],
            };
            steps.add(
                Phase::RowSecurity,
                statements(desired.row_security).join("\n"),
                statements(current.row_security).join("\n"),
            );
        }
        // A rebuilt index (or constraint) is no longer the identity.
        let identity_index_rebuilt = match &desired.replica_identity {
            Some(super::ReplicaIdentity::Index { name }) => {
                let index = |table: &Table| table.indexes.iter().find(|index| &index.name == name).cloned();
                let constraint =
                    |table: &Table| table.constraints.iter().find(|constraint| &constraint.name == name).cloned();
                index(current) != index(desired)
                    || constraint(current) != constraint(desired)
                    || desired.constraints.iter().any(|constraint| &constraint.name == name && rebuilt(constraint))
            }
            _ => false,
        };
        if current.replica_identity != desired.replica_identity || identity_index_rebuilt {
            if current.replica_identity.is_some() {
                steps.add(
                    Phase::ResetReplicaIdentity,
                    render::set_replica_identity(&desired.name, None),
                    render::set_replica_identity(&original.name, original.replica_identity.as_ref()),
                );
            }
            if let Some(identity) = &desired.replica_identity {
                // After its index, which may be built concurrently later.
                let built_later = matches!(identity, super::ReplicaIdentity::Index { name }
                    if desired.indexes.iter().any(|index| &index.name == name && self.later.adds_index(desired, index)));
                steps.add(
                    if built_later { Phase::AddNotValid } else { Phase::ReplicaIdentity },
                    render::set_replica_identity(&desired.name, Some(identity)),
                    render::set_replica_identity(&desired.name, None),
                );
            }
        }
        let rebuild = self.rebuild_dependents || self.rebuild_policies;
        for policy in &current.policies {
            if rebuild || !desired.policies.contains(policy) {
                let restored = original.policies.iter().find(|item| item.name == policy.name).unwrap_or(policy);
                steps.add(
                    Phase::DropPolicy,
                    format!("DROP POLICY {} ON {table};", quote::identifier(&policy.name)),
                    create_policy(original, restored),
                );
            }
        }
        for policy in &desired.policies {
            let kept = current.policies.contains(policy);
            if !kept || (rebuild && current.policies.iter().any(|item| item.name == policy.name)) {
                steps.add(
                    Phase::CreatePolicy,
                    create_policy(desired, policy),
                    format!("DROP POLICY {} ON {table};", quote::identifier(&policy.name)),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{ColumnReference, Constraint};

    fn column(name: &str, data_type: &str) -> Column {
        Column {
            name: name.to_owned(),
            data_type: data_type.to_owned(),
            not_null: false,
            default: None,
            identity: None,
            generated: None,
            collation: None,
        }
    }

    fn table(name: &str, columns: Vec<Column>) -> Table {
        Table {
            name: QualifiedName::new("public", name),
            unlogged: false,
            partition_key: None,
            partition_of: None,
            columns,
            constraints: Vec::new(),
            indexes: Vec::new(),
            triggers: Vec::new(),
            replica_identity: None,
            row_security: None,
            policies: Vec::new(),
            options: Vec::new(),
            depends_on: Vec::new(),
            defaults_depend_on: BTreeMap::new(),
            constraints_depend_on: BTreeMap::new(),
            own_depends_on: Vec::new(),
            parts_depend_on: Vec::new(),
        }
    }

    fn schema(tables: Vec<Table>) -> DatabaseSchema {
        DatabaseSchema { schemas: vec!["public".to_owned()], tables, ..DatabaseSchema::default() }
    }

    #[test]
    fn a_dropped_and_an_added_column_of_the_same_type_is_a_question() {
        let current = schema(vec![table("person", vec![column("full_name", "text"), column("age", "integer")])]);
        let desired = schema(vec![table("person", vec![column("display_name", "text"), column("age", "integer")])]);
        let diff = SchemaDiff::new(current, desired);
        let questions = diff.rename_questions();
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].subject(), "public.person.full_name");
        assert_eq!(questions[0].candidates[0].name, "display_name");
        let refused = diff.generate(&SchemaDiffOptions::default()).unwrap_err().to_string();
        assert!(refused.contains("--rename public.person.full_name=<new name>"), "{refused}");

        let renamed = diff
            .generate(&SchemaDiffOptions {
                renames: vec![RenameAnswer::parse("person.full_name=display_name").unwrap()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(renamed.up, ["ALTER TABLE public.person RENAME COLUMN full_name TO display_name;\n"]);
        assert_eq!(renamed.down, ["ALTER TABLE public.person RENAME COLUMN display_name TO full_name;\n"]);
        assert!(renamed.manual.is_empty());

        let not_renamed = diff.generate(&SchemaDiffOptions { no_renames: true, ..Default::default() }).unwrap();
        assert!(not_renamed.up.concat().starts_with("ALTER TABLE public.person ADD COLUMN display_name text;"));
        assert_eq!(not_renamed.manual.len(), 1);
        assert_eq!(not_renamed.manual[0].object, "column public.person.full_name");
        assert_eq!(not_renamed.down, ["ALTER TABLE public.person DROP COLUMN display_name;\n"]);
    }

    #[test]
    fn columns_of_different_types_are_no_question() {
        let current = schema(vec![table("person", vec![column("age", "integer")])]);
        let desired = schema(vec![table("person", vec![column("born", "date")])]);
        assert!(SchemaDiff::new(current, desired).rename_questions().is_empty());
    }

    #[test]
    fn row_security_may_be_forced_without_being_enabled() {
        let current = table("person", vec![column("name", "text")]);
        let mut desired = current.clone();
        desired.row_security = Some(crate::schema::RowSecurity { enabled: false, forced: true });
        let result = SchemaDiff::new(schema(vec![current]), schema(vec![desired]))
            .generate(&SchemaDiffOptions::default())
            .unwrap();
        assert_eq!(
            result.up,
            [
                "ALTER TABLE public.person DISABLE ROW LEVEL SECURITY;\nALTER TABLE public.person FORCE ROW LEVEL SECURITY;\n"
            ]
        );
        assert_eq!(
            result.down,
            [
                "ALTER TABLE public.person NO FORCE ROW LEVEL SECURITY;\nALTER TABLE public.person DISABLE ROW LEVEL SECURITY;\n"
            ]
        );
    }

    #[test]
    fn a_trigger_that_fires_otherwise_is_recreated_firing_so() {
        let mut current = table("person", vec![column("name", "text")]);
        current.triggers.push(NamedStatement {
            name: "audit".to_owned(),
            definition:
                "CREATE TRIGGER audit AFTER UPDATE ON public.person FOR EACH ROW EXECUTE FUNCTION public.audit()"
                    .to_owned(),
            firing: None,
        });
        let mut desired = current.clone();
        desired.triggers[0].firing = Some(crate::schema::TriggerFiring::Disabled);
        let result = SchemaDiff::new(schema(vec![current]), schema(vec![desired]))
            .generate(&SchemaDiffOptions::default())
            .unwrap();
        let up = result.up.concat();
        assert!(up.starts_with("DROP TRIGGER audit ON public.person;"), "{up}");
        assert!(
            up.ends_with("EXECUTE FUNCTION public.audit();\nALTER TABLE public.person DISABLE TRIGGER audit;\n"),
            "{up}"
        );
        assert!(!result.down.concat().contains("DISABLE"), "{:?}", result.down);
    }

    #[test]
    fn a_replica_identity_using_a_new_index_is_set_after_the_index_is_built() {
        let mut current = table("person", vec![column("email", "text")]);
        current.replica_identity = Some(crate::schema::ReplicaIdentity::Full);
        let mut desired = table("person", vec![column("email", "text")]);
        desired.indexes.push(NamedStatement {
            name: "person_email".to_owned(),
            definition: "CREATE UNIQUE INDEX person_email ON public.person USING btree (email)".to_owned(),
            firing: None,
        });
        desired.replica_identity = Some(crate::schema::ReplicaIdentity::Index { name: "person_email".to_owned() });
        let result = SchemaDiff::new(schema(vec![current]), schema(vec![desired.clone()]))
            .generate(&SchemaDiffOptions::default())
            .unwrap();
        assert_eq!(
            result.up,
            [
                "ALTER TABLE public.person REPLICA IDENTITY DEFAULT;\n",
                "CREATE UNIQUE INDEX CONCURRENTLY person_email ON public.person USING btree (email);\n",
                "ALTER TABLE public.person REPLICA IDENTITY USING INDEX person_email;\n",
            ]
        );
        assert_eq!(
            result.down,
            ["ALTER TABLE public.person REPLICA IDENTITY DEFAULT;\n\nDROP INDEX public.person_email;\n\nALTER TABLE \
                 public.person REPLICA IDENTITY FULL;\n"]
        );

        // The same identity, its index rebuilt: set again after.
        let current = desired.clone();
        desired.indexes[0].definition =
            "CREATE UNIQUE INDEX person_email ON public.person USING btree (lower(email))".to_owned();
        let up = SchemaDiff::new(schema(vec![current]), schema(vec![desired]))
            .generate(&SchemaDiffOptions::default())
            .unwrap()
            .up
            .concat();
        assert!(up.starts_with("ALTER TABLE public.person REPLICA IDENTITY DEFAULT;"), "{up}");
        assert!(up.ends_with("ALTER TABLE public.person REPLICA IDENTITY USING INDEX person_email;\n"), "{up}");
    }

    #[test]
    fn a_table_with_the_same_columns_may_be_renamed() {
        let current = schema(vec![table("people", vec![column("name", "text")])]);
        let desired = schema(vec![table("person", vec![column("name", "text")])]);
        let diff = SchemaDiff::new(current, desired);
        assert_eq!(diff.rename_questions()[0].subject(), "public.people");
        let result = diff
            .generate(&SchemaDiffOptions {
                renames: vec![RenameAnswer::parse("people=person").unwrap()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(result.up, ["ALTER TABLE public.people RENAME TO person;\n"]);
    }

    #[test]
    fn an_answer_naming_no_candidate_is_refused() {
        let current = schema(vec![table("person", vec![column("full_name", "text")])]);
        let desired = schema(vec![table("person", vec![column("display_name", "text")])]);
        let error = SchemaDiff::new(current, desired)
            .generate(&SchemaDiffOptions {
                renames: vec![RenameAnswer::parse("person.full_name=nickname").unwrap()],
                ..Default::default()
            })
            .unwrap_err();
        assert!(error.to_string().contains("nickname is not an added column"), "{error}");
    }

    #[test]
    fn widening_varchar_is_generated_and_other_type_changes_are_left_to_a_person() {
        let current =
            schema(vec![table("person", vec![column("name", "character varying(40)"), column("n", "integer")])]);
        let desired =
            schema(vec![table("person", vec![column("name", "character varying(80)"), column("n", "bigint")])]);
        let result = SchemaDiff::new(current, desired).generate(&SchemaDiffOptions::default()).unwrap();
        assert!(
            result.up.concat().starts_with("ALTER TABLE public.person ALTER COLUMN name TYPE character varying(80);")
        );
        assert_eq!(result.manual.len(), 1);
        assert!(result.manual[0].reason.contains("from integer to bigint"));
        assert!(is_safe_widening("character varying(10)", "text"));
        assert!(!is_safe_widening("text", "character varying(10)"));
        assert!(!is_safe_widening("character varying(10)", "character varying(5)"));
    }

    #[test]
    fn new_tables_come_with_their_constraints_and_the_down_drops_the_table() {
        let mut person = table("person", vec![column("rid", "uuid")]);
        person.constraints.push(Constraint {
            name: "person_pkey".to_owned(),
            kind: ConstraintKind::PrimaryKey,
            definition: "PRIMARY KEY (rid)".to_owned(),
        });
        let result =
            SchemaDiff::new(schema(vec![]), schema(vec![person])).generate(&SchemaDiffOptions::default()).unwrap();
        assert_eq!(
            result.up,
            [
                "CREATE TABLE public.person (\n    rid uuid\n);\nALTER TABLE public.person ADD CONSTRAINT person_pkey PRIMARY KEY (rid);\n"
            ]
        );
        assert_eq!(result.down, ["DROP TABLE public.person;\n"]);
    }

    #[test]
    fn enum_labels_are_added_in_place_and_removed_by_rebuilding_the_type() {
        let mood = |labels: &[&str]| DatabaseSchema {
            enums: vec![EnumType {
                name: QualifiedName::new("public", "mood"),
                labels: labels.iter().map(|label| (*label).to_owned()).collect(),
            }],
            ..DatabaseSchema::default()
        };
        let added = SchemaDiff::new(mood(&["sad", "happy"]), mood(&["sad", "ok", "happy"]))
            .generate(&SchemaDiffOptions::default())
            .unwrap();
        assert_eq!(added.up, ["ALTER TYPE public.mood ADD VALUE 'ok' AFTER 'sad';\n"]);
        assert_eq!(added.up.len(), 1, "nothing else changes, so nothing needs to commit first");
        let removed =
            SchemaDiff::new(mood(&["sad", "happy"]), mood(&["happy"])).generate(&SchemaDiffOptions::default()).unwrap();
        assert!(removed.manual.is_empty(), "{:?}", removed.manual);
        let up = removed.up.concat();
        assert!(up.contains("ALTER TYPE public.mood RENAME TO mood__old;"), "{up}");
        assert!(up.contains("CREATE TYPE public.mood AS ENUM ('happy');"), "{up}");
        assert!(up.contains("DROP TYPE public.mood__old;"), "{up}");
        // The down SQL adds the removed label back in place, first.
        assert_eq!(removed.down, ["ALTER TYPE public.mood ADD VALUE 'sad' BEFORE 'happy';\n"]);
        // And the down SQL of an addition rebuilds the type without it.
        let down = added.down.concat();
        assert!(down.contains("CREATE TYPE public.mood AS ENUM ('sad', 'happy');"), "{down}");
    }

    #[test]
    fn existing_tables_get_indexes_concurrently_and_constraints_validated_later() {
        let current = schema(vec![table("person", vec![column("rid", "uuid"), column("email", "text")])]);
        let mut changed = table("person", vec![column("rid", "uuid"), column("email", "text")]);
        changed.columns[1].not_null = true;
        changed.indexes.push(NamedStatement {
            name: "person_email".to_owned(),
            definition: "CREATE UNIQUE INDEX person_email ON public.person USING btree (email)".to_owned(),
            firing: None,
        });
        changed.constraints.push(Constraint {
            name: "email_has_at".to_owned(),
            kind: ConstraintKind::Check,
            definition: "CHECK ((email ~~ '%@%'::text))".to_owned(),
        });
        let result = SchemaDiff::new(current, schema(vec![changed])).generate(&SchemaDiffOptions::default()).unwrap();
        assert_eq!(
            result.up,
            [
                "CREATE UNIQUE INDEX CONCURRENTLY person_email ON public.person USING btree (email);\n",
                "ALTER TABLE public.person ADD CONSTRAINT person_email_not_null_check CHECK (email IS NOT NULL) NOT VALID;\n\n\
                 ALTER TABLE public.person ADD CONSTRAINT email_has_at CHECK ((email ~~ '%@%'::text)) NOT VALID;\n",
                "ALTER TABLE public.person VALIDATE CONSTRAINT person_email_not_null_check;\n\
                 ALTER TABLE public.person ALTER COLUMN email SET NOT NULL;\n\
                 ALTER TABLE public.person DROP CONSTRAINT person_email_not_null_check;\n\n\
                 ALTER TABLE public.person VALIDATE CONSTRAINT email_has_at;\n",
            ]
        );
        assert_eq!(
            result.down,
            ["ALTER TABLE public.person DROP CONSTRAINT email_has_at;\n\n\
              ALTER TABLE public.person DROP CONSTRAINT IF EXISTS person_email_not_null_check;\n\n\
              DROP INDEX public.person_email;\n\n\
              ALTER TABLE public.person ALTER COLUMN email DROP NOT NULL;\n"]
        );
        for file in &result.up {
            assert!(crate::sql_text::outside_transaction(file).is_ok(), "{file}");
        }
    }

    #[test]
    fn strings_with_backslashes_in_an_index_built_concurrently_are_written_as_escape_strings() {
        let current = schema(vec![table("member", vec![column("email", "text")])]);
        let mut changed = table("member", vec![column("email", "text")]);
        changed.indexes.push(NamedStatement {
            name: "member_digits".to_owned(),
            definition:
                r#"CREATE INDEX member_digits ON public.member USING btree (email) WHERE (email ~ '\d''s'::text)"#
                    .to_owned(),
            firing: None,
        });
        changed.indexes.push(NamedStatement {
            name: "member_\"odd'".to_owned(),
            definition:
                r#"CREATE INDEX "member_""odd'" ON public.member USING btree (replace(email, '\'''::text, 'x'::text))"#
                    .to_owned(),
            firing: None,
        });
        let result = SchemaDiff::new(current, schema(vec![changed])).generate(&SchemaDiffOptions::default()).unwrap();
        assert_eq!(
            result.up,
            [
                "CREATE INDEX CONCURRENTLY \"member_\"\"odd'\" ON public.member USING btree (replace(email, E'\\\\'''::text, 'x'::text));\n",
                "CREATE INDEX CONCURRENTLY member_digits ON public.member USING btree (email) WHERE (email ~ E'\\\\d''s'::text);\n",
            ]
        );
        for file in &result.up {
            assert!(
                matches!(
                    crate::sql_text::outside_transaction(file),
                    Ok(Some(crate::sql_text::OutsideTransaction::CreateIndex { .. }))
                ),
                "{file}"
            );
        }
    }

    #[test]
    fn added_enum_labels_commit_before_the_changes_that_may_use_them() {
        let with = |labels: &[&str], columns: Vec<Column>| DatabaseSchema {
            enums: vec![EnumType {
                name: QualifiedName::new("public", "mood"),
                labels: labels.iter().map(|label| (*label).to_owned()).collect(),
            }],
            ..schema(vec![table("person", columns)])
        };
        let mut mood = column("mood", "public.mood");
        mood.default = Some("'ok'::public.mood".to_owned());
        let result = SchemaDiff::new(with(&["sad", "happy"], Vec::new()), with(&["sad", "ok", "happy"], vec![mood]))
            .generate(&SchemaDiffOptions::default())
            .unwrap();
        assert_eq!(result.up[0], "ALTER TYPE public.mood ADD VALUE 'ok' AFTER 'sad';\n");
        assert!(!result.up[1].contains("ADD VALUE") && result.up[1].contains("ADD COLUMN mood"), "{:?}", result.up);
    }

    #[test]
    fn renaming_a_column_carries_its_sequence_and_constraints_along() {
        let mut current_table = table("person", vec![column("old", "integer")]);
        current_table.constraints.push(Constraint {
            name: "positive".to_owned(),
            kind: ConstraintKind::Check,
            definition: "CHECK ((old > 0))".to_owned(),
        });
        let mut desired_table = table("person", vec![column("new", "integer")]);
        desired_table.constraints.push(Constraint {
            name: "positive".to_owned(),
            kind: ConstraintKind::Check,
            definition: "CHECK ((new > 0))".to_owned(),
        });
        let sequence = |column: &str| Sequence {
            name: QualifiedName::new("public", "person_seq"),
            data_type: "bigint".to_owned(),
            options: crate::schema::SequenceOptions::defaults("bigint", 1),
            owned_by: Some(ColumnReference {
                table: QualifiedName::new("public", "person"),
                column: column.to_owned(),
            }),
        };
        let mut current = schema(vec![current_table]);
        current.sequences.push(sequence("old"));
        let mut desired = schema(vec![desired_table]);
        desired.sequences.push(sequence("new"));
        let result = SchemaDiff::new(current, desired)
            .generate(&SchemaDiffOptions {
                renames: vec![RenameAnswer::parse("person.old=new").unwrap()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(result.up, ["ALTER TABLE public.person RENAME COLUMN old TO new;\n"]);
    }

    #[test]
    fn renaming_a_column_rewrites_generated_columns_partitions_and_foreign_keys_as_postgresql_does() {
        use crate::schema::{Generated, GeneratedKind, Partition};
        let side = |name: &str| {
            let quoted = quote::identifier(name);
            let mut generated = column("doubled", "integer");
            generated.generated =
                Some(Generated { expression: format!("({quoted} * 2)"), kind: GeneratedKind::Stored });
            let parent = table("measure", vec![column(name, "integer"), generated]);
            let mut partition = table("measure_1", Vec::new());
            partition.partition_of =
                Some(Partition { parent: QualifiedName::new("public", "measure"), bound: "DEFAULT".to_owned() });
            partition.indexes.push(NamedStatement {
                name: "measure_1_value".to_owned(),
                definition: format!("CREATE INDEX measure_1_value ON public.measure_1 USING btree ({quoted})"),
                firing: None,
            });
            let mut referencing = table("reading", vec![column("value", "integer")]);
            referencing.constraints.push(Constraint {
                name: "reading_value_fkey".to_owned(),
                kind: ConstraintKind::ForeignKey,
                definition: format!("FOREIGN KEY (value) REFERENCES public.measure(id, {quoted})"),
            });
            schema(vec![parent, partition, referencing])
        };
        let result = SchemaDiff::new(side("value"), side("Value"))
            .generate(&SchemaDiffOptions {
                renames: vec![RenameAnswer::parse("measure.value=Value").unwrap()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(result.up, ["ALTER TABLE public.measure RENAME COLUMN value TO \"Value\";\n"]);
        assert!(result.manual.is_empty(), "{:?}", result.manual);
    }

    #[test]
    fn a_late_function_whose_old_column_name_is_also_a_parameter_is_restored_by_hand() {
        use crate::schema::{Function, RoutineKind};
        // Its new body reads a column the migration adds, so the down SQL
        // must restore its old body before dropping that column, while the
        // rename is still in place; `amount` there is both the renamed
        // column and the parameter, so which to rewrite is not known.
        let function = |body: &str| Function {
            name: QualifiedName::new("public", "total"),
            arguments: "amount integer".to_owned(),
            argument_types: "integer".to_owned(),
            kind: RoutineKind::Function,
            definition: format!(
                "CREATE OR REPLACE FUNCTION public.total(amount integer)\n RETURNS bigint\n LANGUAGE sql\nBEGIN ATOMIC\n \
                 {body};\nEND\n"
            ),
            depends_on: vec!["table public.item".to_owned()],
        };
        let user = Function {
            name: QualifiedName::new("public", "twice"),
            arguments: String::new(),
            argument_types: String::new(),
            kind: RoutineKind::Function,
            definition: "CREATE OR REPLACE FUNCTION public.twice()\n RETURNS bigint\n LANGUAGE sql\nBEGIN ATOMIC\n \
                         SELECT 2 * public.total(1);\nEND\n"
                .to_owned(),
            depends_on: vec!["function public.total(integer)".to_owned()],
        };
        let mut current = schema(vec![table("item", vec![column("id", "integer"), column("amount", "integer")])]);
        current.functions =
            vec![function("SELECT sum(item.amount) FROM public.item WHERE item.id = total.amount"), user.clone()];
        let mut desired = schema(vec![table(
            "item",
            vec![column("id", "integer"), column("quantity", "integer"), column("discount", "integer")],
        )]);
        desired.functions = vec![
            function("SELECT sum(item.quantity - item.discount) FROM public.item WHERE item.id = total.amount"),
            user,
        ];
        let result = SchemaDiff::new(current, desired)
            .generate(&SchemaDiffOptions {
                renames: vec![RenameAnswer::parse("item.amount=quantity").unwrap()],
                ..Default::default()
            })
            .unwrap();
        assert!(result.manual.is_empty(), "{:?}", result.manual);
        let objects: Vec<&str> = result.down_manual.iter().map(|change| change.object.as_str()).collect();
        assert_eq!(objects, ["function public.total(integer)"], "{:?}", result.down_manual);
        assert!(result.down_manual[0].reason.contains("cannot tell which amount"), "{:?}", result.down_manual);
        // The old body comes back at the end, once the rename is undone.
        let down = result.down.concat();
        let position = |text: &str| down.find(text).unwrap_or_else(|| panic!("{text} in {down}"));
        assert!(position("RENAME COLUMN quantity TO amount") < position("sum(item.amount)"), "{down}");
        assert_eq!(down.matches("CREATE OR REPLACE FUNCTION public.total").count(), 1, "{down}");
    }

    #[test]
    fn functions_follow_a_renamed_table_and_are_restored_after_the_renames_are_undone() {
        use crate::schema::{Function, RoutineKind};
        let function = |name: &str, body: &str, table: &str| Function {
            name: QualifiedName::new("public", name),
            arguments: String::new(),
            argument_types: String::new(),
            kind: RoutineKind::Function,
            definition: format!(
                "CREATE OR REPLACE FUNCTION public.{name}()\n RETURNS bigint\n LANGUAGE sql\nBEGIN ATOMIC\n {body};\nEND\n"
            ),
            depends_on: vec![format!("table public.{table}")],
        };
        let columns = || vec![column("id", "integer")];
        let mut current = schema(vec![table("person", columns())]);
        current.functions = vec![
            function("counted", "SELECT count(*) FROM public.person", "person"),
            function("largest", "SELECT max(id) FROM public.person", "person"),
        ];
        let mut desired = schema(vec![table("people", columns())]);
        // PostgreSQL prints the renamed table in the body: no change. The
        // other function's body changes too.
        desired.functions = vec![
            function("counted", "SELECT count(*) FROM public.people", "people"),
            function("largest", "SELECT min(id) FROM public.people", "people"),
        ];
        let result = SchemaDiff::new(current, desired)
            .generate(&SchemaDiffOptions {
                renames: vec![RenameAnswer::parse("person=people").unwrap()],
                ..Default::default()
            })
            .unwrap();
        let (up, down) = (result.up.concat(), result.down.concat());
        assert!(!up.contains("counted"), "{up}");
        assert!(up.contains("min(id) FROM public.people"), "{up}");
        let position = |text: &str| down.find(text).unwrap_or_else(|| panic!("{text} in {down}"));
        assert!(position("RENAME TO person") < position("max(id) FROM public.person"), "{down}");
    }

    #[test]
    fn what_depends_on_a_dropped_constraint_or_a_rebuilt_view_is_rebuilt_around_it() {
        use crate::schema::{Function, RoutineKind};
        let view = |name: &str, definition: &str, depends_on: &[&str]| View {
            name: QualifiedName::new("public", name),
            materialized: false,
            definition: definition.to_owned(),
            options: Vec::new(),
            indexes: Vec::new(),
            replica_identity: None,
            triggers: Vec::new(),
            depends_on: depends_on.iter().map(|key| (*key).to_owned()).collect(),
            parts_depend_on: Vec::new(),
            populated: true,
        };
        let function = |name: &str, depends_on: &str| Function {
            name: QualifiedName::new("public", name),
            arguments: String::new(),
            argument_types: String::new(),
            kind: RoutineKind::Function,
            definition: format!(
                "CREATE OR REPLACE FUNCTION public.{name}()\n RETURNS bigint\n LANGUAGE sql\nBEGIN ATOMIC\n SELECT 1;\nEND\n"
            ),
            depends_on: vec![depends_on.to_owned()],
        };
        let team = |key: &str| {
            let mut team = table("team", vec![column("id", "integer"), column("name", "text")]);
            team.constraints.push(Constraint {
                name: key.to_owned(),
                kind: ConstraintKind::PrimaryKey,
                definition: "PRIMARY KEY (id)".to_owned(),
            });
            team
        };
        let build = |key: &str, cheap: &str| {
            let mut checked = table("checked", vec![column("id", "integer")]);
            checked.depends_on = vec!["function public.used_by_a_check()".to_owned()];
            let mut schema = schema(vec![team(key), checked]);
            let sizes = " SELECT id, name, count(*) AS size FROM public.team GROUP BY id;";
            schema.views = vec![
                view("cheap", cheap, &["table public.team"]),
                view("team_sizes", sizes, &["table public.team", &format!("constraint public.team.{key}")]),
            ];
            schema.functions =
                vec![function("reads_cheap", "view public.cheap"), function("used_by_a_check", "view public.cheap")];
            schema
        };
        let result = SchemaDiff::new(build("team_pk", " SELECT 1;"), build("team_pkey", " SELECT 2;"))
            .generate(&SchemaDiffOptions::default())
            .unwrap();
        let up = result.up.concat();
        let position = |text: &str| up.find(text).unwrap_or_else(|| panic!("{text} in {up}"));
        assert!(position("DROP VIEW public.team_sizes;") < position("DROP CONSTRAINT team_pk;"), "{up}");
        assert!(position("ADD CONSTRAINT team_pkey") < position("CREATE VIEW public.team_sizes"), "{up}");
        assert!(position("DROP FUNCTION public.reads_cheap()") < position("DROP VIEW public.cheap;"), "{up}");
        assert!(position("CREATE VIEW public.cheap") < position("FUNCTION public.reads_cheap()\n"), "{up}");
        // A function a check uses is left to a person.
        assert!(!up.contains("FUNCTION public.used_by_a_check"), "{up}");
        assert!(result.manual.iter().any(|change| change.object == "function public.used_by_a_check()"));
    }

    #[test]
    fn new_objects_are_created_in_dependency_order_and_function_bodies_are_not_checked() {
        use crate::schema::{Domain, Function, RoutineKind};
        let domain = |name: &str, base: &str, depends_on: &[&str]| Domain {
            name: QualifiedName::new("public", name),
            base_type: base.to_owned(),
            not_null: false,
            default: None,
            collation: None,
            constraints: Vec::new(),
            depends_on: depends_on.iter().map(|key| (*key).to_owned()).collect(),
            constraints_depend_on: BTreeMap::new(),
            default_depends_on: Vec::new(),
            own_depends_on: Vec::new(),
        };
        let mut desired = schema(vec![table("person", vec![column("age", "public.a_age")])]);
        desired.tables[0].depends_on = vec!["domain public.a_age".to_owned()];
        // `a_age` sorts first by name but is based on `z_years`.
        desired.domains =
            vec![domain("a_age", "public.z_years", &["domain public.z_years"]), domain("z_years", "integer", &[])];
        desired.functions = vec![Function {
            name: QualifiedName::new("public", "people"),
            arguments: String::new(),
            argument_types: String::new(),
            kind: RoutineKind::Function,
            definition: "CREATE OR REPLACE FUNCTION public.people()\n RETURNS bigint\n LANGUAGE sql\nAS $function$SELECT count(*) FROM public.person$function$\n".to_owned(),
            depends_on: Vec::new(),
        }];
        let result = SchemaDiff::new(schema(vec![]), desired).generate(&SchemaDiffOptions::default()).unwrap();
        let (up, down) = (result.up.concat(), result.down.concat());
        let position = |text: &str| up.find(text).unwrap_or_else(|| panic!("{text} in {up}"));
        assert!(up.starts_with("SET LOCAL check_function_bodies = off;\n"), "{up}");
        assert!(down.starts_with("SET LOCAL check_function_bodies = off;\n"), "{down}");
        assert!(position("CREATE DOMAIN public.z_years") < position("CREATE DOMAIN public.a_age"), "{up}");
        assert!(position("CREATE DOMAIN public.a_age") < position("CREATE TABLE public.person"), "{up}");
        let drop = |text: &str| down.find(text).unwrap_or_else(|| panic!("{text} in {down}"));
        assert!(drop("DROP TABLE public.person") < drop("DROP DOMAIN public.a_age"), "{down}");
        assert!(drop("DROP DOMAIN public.a_age") < drop("DROP DOMAIN public.z_years"), "{down}");
    }

    #[test]
    fn a_default_closing_a_cycle_through_an_atomic_function_is_set_after_the_function() {
        use crate::schema::{Function, RoutineKind};
        let mut number = column("number", "bigint");
        number.default = Some("public.counted_rows()".to_owned());
        let mut counted = table("counted", vec![column("id", "integer"), number]);
        counted.depends_on = vec!["function public.counted_rows()".to_owned()];
        counted.defaults_depend_on =
            BTreeMap::from([("number".to_owned(), vec!["function public.counted_rows()".to_owned()])]);
        let mut desired = schema(vec![counted]);
        desired.functions = vec![Function {
            name: QualifiedName::new("public", "counted_rows"),
            arguments: String::new(),
            argument_types: String::new(),
            kind: RoutineKind::Function,
            definition: "CREATE OR REPLACE FUNCTION public.counted_rows()\n RETURNS bigint\n LANGUAGE sql\nBEGIN ATOMIC\n SELECT count(*) AS count\n    FROM public.counted;\nEND\n".to_owned(),
            depends_on: vec!["table public.counted".to_owned()],
        }];
        let result = SchemaDiff::new(schema(vec![]), desired).generate(&SchemaDiffOptions::default()).unwrap();
        let (up, down) = (result.up.concat(), result.down.concat());
        let position = |text: &str| up.find(text).unwrap_or_else(|| panic!("{text} in {up}"));
        assert!(up.contains("    number bigint\n"), "{up}");
        assert!(position("CREATE TABLE public.counted") < position("CREATE OR REPLACE FUNCTION"), "{up}");
        assert!(
            position("CREATE OR REPLACE FUNCTION")
                < position("ALTER TABLE public.counted ALTER COLUMN number SET DEFAULT public.counted_rows();"),
            "{up}"
        );
        let drop = |text: &str| down.find(text).unwrap_or_else(|| panic!("{text} in {down}"));
        assert!(drop("ALTER TABLE public.counted ALTER COLUMN number DROP DEFAULT;") < drop("DROP FUNCTION"), "{down}");
        assert!(drop("DROP FUNCTION") < drop("DROP TABLE public.counted"), "{down}");
    }

    #[test]
    fn a_new_cycle_through_a_partition_key_is_refused_even_with_a_default_closing_it_too() {
        use crate::schema::{Function, RoutineKind};
        let need = || vec!["function public.counted_rows()".to_owned()];
        let mut number = column("number", "bigint");
        number.default = Some("public.counted_rows()".to_owned());
        let mut counted = table("counted", vec![column("id", "integer"), number]);
        counted.partition_key = Some("RANGE (public.counted_rows())".to_owned());
        counted.depends_on = need();
        counted.own_depends_on = need();
        counted.defaults_depend_on = BTreeMap::from([("number".to_owned(), need())]);
        let mut desired = schema(vec![counted]);
        desired.functions = vec![Function {
            name: QualifiedName::new("public", "counted_rows"),
            arguments: String::new(),
            argument_types: String::new(),
            kind: RoutineKind::Function,
            definition: "CREATE OR REPLACE FUNCTION public.counted_rows()\n RETURNS bigint\n LANGUAGE sql\n IMMUTABLE\nBEGIN ATOMIC\n SELECT count(*) AS count\n    FROM public.counted;\nEND\n".to_owned(),
            depends_on: vec!["table public.counted".to_owned()],
        }];
        let cycle = desired.render_sql().unwrap_err();
        assert_eq!(cycle.objects, ["function public.counted_rows()", "table public.counted"]);
        let message =
            SchemaDiff::new(schema(vec![]), desired).generate(&SchemaDiffOptions::default()).unwrap_err().to_string();
        assert!(message.contains("function public.counted_rows() needs table public.counted needs"), "{message}");
    }

    #[test]
    fn replace_word_leaves_strings_and_other_quoted_identifiers_alone() {
        assert_eq!(
            replace_word("('value: '::text || value) || \"value x\" || 'it''s value'", "value", "val"),
            "('value: '::text || val) || \"value x\" || 'it''s value'"
        );
        assert_eq!(replace_word("E'\\' value' || value", "value", "val"), "E'\\' value' || val");
        assert_eq!(replace_word("$q$ value $q$ || $1 || value", "value", "val"), "$q$ value $q$ || $1 || val");
        assert_eq!(replace_word("\"Value\" || \"Value x\"", "\"Value\"", "\"Val\""), "\"Val\" || \"Value x\"");
        assert_eq!(replace_word("old.old", "old", "new"), "new.new");
        assert!(mentions("'value: '", "value"));
        assert!(!mentions("values", "value"));
    }

    #[test]
    fn replace_word_matches_whole_identifiers_only() {
        assert_eq!(
            replace_word("CHECK ((old > 0) AND (older > 0))", "old", "new"),
            "CHECK ((new > 0) AND (older > 0))"
        );
    }

    #[test]
    fn only_foreign_keys_that_need_a_dropped_key_are_added_again_and_without_a_long_lock() {
        let constraint = |name: &str, kind, definition: &str| Constraint {
            name: name.to_owned(),
            kind,
            definition: definition.to_owned(),
        };
        let index = |name: &str, definition: &str| NamedStatement {
            name: name.to_owned(),
            definition: definition.to_owned(),
            firing: None,
        };
        let mut thing = table("thing", vec![column("id", "integer"), column("code", "text"), column("tag", "text")]);
        thing.constraints.push(constraint("thing_pk", ConstraintKind::PrimaryKey, "PRIMARY KEY (id)"));
        thing.indexes.push(index("thing_code", "CREATE UNIQUE INDEX thing_code ON public.thing USING btree (code)"));
        thing.indexes.push(index("thing_tag", "CREATE UNIQUE INDEX thing_tag ON public.thing USING btree (tag)"));
        let mut holder = table("holder", vec![column("thing_id", "integer"), column("code", "text")]);
        holder.constraints.push(constraint(
            "holder_thing_id_fkey",
            ConstraintKind::ForeignKey,
            "FOREIGN KEY (thing_id) REFERENCES public.thing(id)",
        ));
        holder.constraints.push(constraint(
            "holder_code_fkey",
            ConstraintKind::ForeignKey,
            "FOREIGN KEY (code) REFERENCES public.thing(code)",
        ));
        let current = schema(vec![thing.clone(), holder.clone()]);
        // The primary key renamed, an index no foreign key uses dropped.
        thing.constraints[0].name = "thing_pkey".to_owned();
        thing.indexes.retain(|index| index.name != "thing_tag");
        let desired = schema(vec![thing, holder]);
        let result = SchemaDiff::new(current, desired).generate(&SchemaDiffOptions::default()).unwrap();
        let up = result.up.concat();
        assert!(!up.contains("holder_code_fkey"), "{up}");
        let (main, later) = (&result.up[0], result.up[1..].concat());
        assert!(main.contains("ALTER TABLE public.holder DROP CONSTRAINT holder_thing_id_fkey;"), "{up}");
        assert!(!main.contains("ADD CONSTRAINT holder_thing_id_fkey"), "{up}");
        assert!(
            later.contains(
                "ADD CONSTRAINT holder_thing_id_fkey FOREIGN KEY (thing_id) REFERENCES public.thing(id) NOT VALID;"
            ),
            "{up}"
        );
        assert!(later.contains("ALTER TABLE public.holder VALIDATE CONSTRAINT holder_thing_id_fkey;"), "{up}");
    }

    #[test]
    fn the_columns_of_keys_are_read_conservatively() {
        let columns = |names: &[&str]| Some(names.iter().map(|name| (*name).to_owned()).collect::<BTreeSet<String>>());
        assert_eq!(key_columns("PRIMARY KEY (id, \"Other\")"), columns(&["id", "Other"]));
        assert_eq!(key_columns("UNIQUE NULLS NOT DISTINCT (code)"), columns(&["code"]));
        assert_eq!(
            key_columns("CREATE UNIQUE INDEX \"x USING y (z)\" ON ONLY public.t USING btree (a) INCLUDE (b)"),
            columns(&["a"])
        );
        assert_eq!(key_columns("CREATE UNIQUE INDEX i ON public.t USING btree (a) WHERE (a > 0)"), columns(&[]));
        assert_eq!(key_columns("CREATE UNIQUE INDEX i ON public.t USING btree (lower(a))"), None);
        assert_eq!(key_columns("CREATE UNIQUE INDEX i ON public.t USING btree (a DESC)"), None);
    }
}
