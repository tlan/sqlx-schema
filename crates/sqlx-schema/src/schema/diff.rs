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
    Column, CompositeAttribute, CompositeType, ConstraintKind, DatabaseSchema, Domain, EnumType, Function, Identity,
    IdentityKind, NamedStatement, QualifiedName, Sequence, Table, View,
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
    /// See [`SchemaDiff::allow_table_rewrite`].
    allow_table_rewrite: bool,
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
    /// Views and routines (and what needs them) reading a composite type
    /// rebuilt in [`Phase::RecreateEnum`], created once it has its new
    /// attributes ([`Steps::after_rebuild`]); the down SQL drops them before
    /// rebuilding it as it was.
    CreateAfterRebuild,
    /// The materialized views created here filled, when some are created
    /// in [`Phase::CreateAfterRebuild`].
    RefreshAfterRebuild,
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
    /// The keys of the creations made after a composite type's rebuild
    /// ([`Phase::CreateAfterRebuild`]), which the rebuilds leave alone.
    after_rebuild: BTreeSet<String>,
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
        // An empty up (a change the up SQL makes otherwise) adds nothing.
        let up = if up.is_empty() { Vec::new() } else { vec![up] };
        self.steps.entry(phase).or_default().push(Step { up, down, subject });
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

    /// The keys of the pending creations of views and routines that need
    /// one of `holders` (what holds a composite type rebuilt), and of those
    /// needing one of them: created after the rebuild, once the type has its
    /// new attributes ([`Phase::CreateAfterRebuild`]).
    fn needing(&self, desired: &DatabaseSchema, holders: &BTreeSet<String>) -> BTreeSet<String> {
        let mut after: BTreeSet<String> = BTreeSet::new();
        if holders.is_empty() {
            return after;
        }
        let dependencies = render::creation_dependencies(desired);
        let needs_of = |key: &str| dependencies.get(key).map_or(&[][..], Vec::as_slice);
        loop {
            let before = after.len();
            for creation in &self.creates {
                let reads_type = (is_view_key(&creation.key) || creation.key.starts_with("function "))
                    && needs_of(&creation.key).iter().any(|need| holders.contains(need));
                if reads_type || needs_of(&creation.key).iter().any(|need| after.contains(need)) {
                    after.insert(creation.key.clone());
                }
            }
            if after.len() == before {
                return after;
            }
        }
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
        let mut after_nodes = Vec::new();
        let after = std::mem::take(&mut self.after_rebuild);
        for creation in creates {
            let is_after = after.contains(&creation.key);
            let is_late = late.contains(&creation.key) || is_after;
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
            if is_after {
                let needs = needs_of(&creation.key).to_vec();
                after_nodes.push(LateNode { key: Some(creation.key), needs, step });
            } else if is_late {
                let needs = needs_of(&creation.key).to_vec();
                late_nodes.push(LateNode { key: Some(creation.key), needs, step });
            } else {
                early_steps.push(step);
            }
        }
        let names = quoted_names(desired);
        // Changes of existing objects naming one created after a rebuild
        // (a default calling such a routine) go after it too.
        if !after.is_empty() {
            after_nodes.extend(self.take_steps_needing(&after, needs_of, &names));
        }
        late_nodes.extend(self.take_steps_needing(&late, needs_of, &names));
        let late_steps = LateNode::in_dependency_order(late_nodes);
        let after_steps = LateNode::in_dependency_order(after_nodes);
        if !after.is_empty() {
            // Filled once those exist.
            let refreshes = self.steps.remove(&Phase::RefreshMaterializedView).unwrap_or_default();
            self.steps.entry(Phase::RefreshAfterRebuild).or_default().extend(refreshes);
            // What else the migration adds before the rebuild cannot name
            // them (an index, trigger or policy calling such a routine).
            let early = [
                Phase::SequenceOwner,
                Phase::CreateIndex,
                Phase::AddForeignKey,
                Phase::CreateTrigger,
                Phase::RowSecurity,
                Phase::ReplicaIdentity,
                Phase::CreatePolicy,
            ];
            for phase in early {
                for step in self.steps.get(&phase).into_iter().flatten() {
                    let text = step.up.join("\n");
                    for key in after.iter().filter(|key| names.get(*key).is_some_and(|name| mentions(&text, name))) {
                        self.manual.push(ManualChange {
                            object: key.clone(),
                            reason: "reads a composite type rebuilt here and is named by an index, trigger or \
                                     policy the migration adds before that rebuild; add that by hand after it"
                                .to_owned(),
                        });
                    }
                }
            }
        }
        self.steps.entry(Phase::CreateAfterRebuild).or_default().extend(after_steps);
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
        SchemaDiff { current, desired, allow_table_rewrite: false }
    }

    /// Lets an enum rebuild (labels removed or reordered) rewrite a table
    /// PostgreSQL cannot change in place: one whose partition key uses the
    /// enum, or before PostgreSQL 17 one whose generated column does. The
    /// table (with its partitions) is created again and every row copied
    /// into it, under a lock that blocks all access to it meanwhile; its
    /// owner, privileges and comments are kept. Without this such a table
    /// is left to a person.
    #[must_use]
    pub fn allow_table_rewrite(mut self) -> Self {
        self.allow_table_rewrite = true;
        self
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
            allow_table_rewrite: self.allow_table_rewrite,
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
    // A file saving what objects it drops keep ([`KeptObject`]) first
    // creates the table for it.
    for statements in [&mut main, &mut down] {
        if statements.iter().any(|statement| statement.contains("DELETE FROM pg_temp.sqlx_schema_kept")) {
            statements.insert(0, KEPT_TABLE.to_owned());
        }
    }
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
    /// [`SchemaDiff::allow_table_rewrite`].
    allow_table_rewrite: bool,
}

impl Differ<'_> {
    fn run(&self, steps: &mut Steps) {
        self.namespaces(steps);
        let mut type_rebuilds = self.enums(steps);
        type_rebuilds.extend(self.domains(steps));
        let composite_rebuilds = self.composite_types(steps);
        // What holds a composite type rebuilt (the types and tables built
        // on it): views and routines the migration creates or changes that
        // need any of it are created after the rebuild.
        let holders: BTreeSet<String> = composite_rebuilds
            .iter()
            .flat_map(|rebuild| {
                [self.current, self.desired]
                    .into_iter()
                    .flat_map(|schema| TypesBuiltOn::of(schema, &rebuild.key).built_on)
            })
            .collect();
        type_rebuilds.extend(composite_rebuilds);
        self.sequences(steps);
        let blocked = self.views_blocked_by_manual_changes();
        // Routines taking or returning such a type, and views and routines
        // reading any of these (directly or through each other: a view may
        // read an attribute through an unchanged view), before or after, count
        // too.
        let mut readers = holders.clone();
        loop {
            let before = readers.len();
            let schemas = [self.current, self.desired];
            let views =
                schemas.iter().flat_map(|schema| schema.views.iter().map(|view| (view_key(view), &view.depends_on)));
            let functions = schemas.iter().flat_map(|schema| {
                schema
                    .functions
                    .iter()
                    .map(|function| (format!("function {}", function.signature()), &function.depends_on))
            });
            for (key, needs) in views.chain(functions) {
                if needs.iter().any(|need| readers.contains(need)) {
                    readers.insert(key);
                }
            }
            if readers.len() == before {
                break;
            }
        }
        let rebuilt = self.objects_to_rebuild(steps, &blocked, &readers);
        self.functions(steps, &rebuilt);
        self.tables(steps, &rebuilt);
        self.views(steps, &rebuilt, &blocked);
        steps.after_rebuild = steps.needing(self.desired, &readers);
        self.rebuild_types(steps, &type_rebuilds, &rebuilt, &blocked);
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
            match render::placeholder_for(self.desired, key) {
                // A function in a cycle no part added later breaks: created
                // first as a placeholder, replaced once what it reads
                // exists. The down SQL puts the placeholder back, so the
                // function no longer needs what is dropped before it.
                Some((placeholder_key, placeholder)) => {
                    steps.creates.push(Creation::new(placeholder_key, placeholder.clone(), drop));
                    steps.creates.push(Creation::new(key, create, placeholder));
                }
                None => steps.creates.push(Creation::new(key, create, drop)),
            }
            // Parts closing a dependency cycle, added once what they need exists.
            steps.creates.extend(
                render::parts_added_later(self.desired, key)
                    .into_iter()
                    .map(|(part_key, create, drop)| Creation::new(part_key, create, drop)),
            );
        }
    }

    /// Enums; returns those the up SQL rebuilds ([`Differ::rebuild_enums`]
    /// writes that once the views are known).
    fn enums(&self, steps: &mut Steps) -> Vec<PendingRebuild> {
        let mut rebuilds = Vec::new();
        for desired in &self.desired.enums {
            let key = format!("enum {}", desired.name);
            match self.current.enums.iter().find(|current| current.name == desired.name) {
                None => self.create_object(steps, &key, format!("DROP TYPE {};", desired.name.sql())),
                Some(current) if current.labels != desired.labels => {
                    if self.enum_labels(steps, current, desired) {
                        rebuilds.push(PendingRebuild {
                            key: key.clone(),
                            name: desired.name.clone(),
                            create: enum_create(&desired.name, &desired.labels),
                            after_columns: Vec::new(),
                            why: "labels are removed or reordered, so the up SQL rebuilds the type; rows holding a \
                                  removed label make it fail"
                                .to_owned(),
                            refused: "labels removed or reordered".to_owned(),
                            shapes: None,
                            undo: None,
                        });
                    }
                }
                Some(_) => {}
            }
        }
        for current in &self.current.enums {
            if !self.desired.enums.iter().any(|desired| desired.name == current.name) {
                steps.manual(format!("enum {}", current.name), "dropped; drop it by hand once nothing uses it");
            }
        }
        rebuilds
    }

    /// The up SQL's rebuild of each enum in `rebuilds`, at the end of the
    /// direction. Its materialized views are filled again as they are then:
    /// one the migration creates or rebuilds (outside `blocked`) as the
    /// desired schema has it, another as the database does (whether a
    /// materialized view holds rows is not compared, so the desired
    /// schema's flag need not be the database's).
    fn rebuild_types(
        &self,
        steps: &mut Steps,
        rebuilds: &[PendingRebuild],
        rebuilt: &BTreeSet<String>,
        blocked: &BTreeSet<String>,
    ) {
        if rebuilds.is_empty() {
            return;
        }
        let mut in_database = self.schema_with_manual_changes_left();
        // Created after the rebuilds ([`Phase::CreateAfterRebuild`]).
        let after = &steps.after_rebuild;
        in_database.views.retain(|view| !after.contains(&view_key(view)));
        in_database.functions.retain(|function| !after.contains(&format!("function {}", function.signature())));
        in_database.tables.retain(|table| !after.contains(&format!("table {}", table.name)));
        in_database.domains.retain(|domain| !after.contains(&format!("domain {}", domain.name)));
        in_database.composite_types.retain(|composite| !after.contains(&format!("type {}", composite.name)));
        for view in in_database.views.iter_mut().filter(|view| view.materialized) {
            let key = view_key(view);
            let created = !blocked.contains(&key)
                && (rebuilt.contains(&key) || !self.current.views.iter().any(|current| view_key(current) == key));
            if created {
                continue;
            }
            if let Some(current) = self.current.views.iter().find(|current| view_key(current) == key) {
                view.populated = current.populated;
            }
        }
        for pending in rebuilds {
            let object = &pending.key;
            if let Some(shapes) = &pending.shapes
                && let Some(reason) = self.composite_conflict(&in_database, pending, shapes, &steps.after_rebuild)
            {
                steps.manual(object.clone(), format!("{}; {reason}", pending.refused));
                continue;
            }
            let later = self.later_files();
            let change = TypeChange {
                schema: &in_database,
                key: &pending.key,
                name: &pending.name,
                create: &pending.create,
                after_columns: &pending.after_columns,
                later: Some(&later),
                server_major_version: self.current.server_major_version,
                allow_table_rewrite: self.allow_table_rewrite,
                shapes: pending.shapes.as_ref(),
            };
            let result = recreate_type(&change);
            // The down SQL's rebuild back, at the same point of the down SQL
            // (the database then is as here).
            let undone = pending.undo.as_ref().map(|undo| {
                if let Some(reason) = undo.shapes.as_ref().and_then(|shapes| nulls_refused(self.original, shapes)) {
                    return (undo, Err(reason));
                }
                let change = TypeChange {
                    create: &undo.create,
                    after_columns: &undo.after_columns,
                    shapes: undo.shapes.as_ref(),
                    name: &undo.name,
                    ..change
                };
                (undo, recreate_type(&change))
            });
            // A composite type rebuilt has its new attributes for the
            // rebuilds after it (of a type built on it, say).
            if result.is_ok()
                && let Some(rebuilt) = self.desired.composite_types.iter().find(|item| item.name == pending.name)
                && let Some(held) = in_database.composite_types.iter_mut().find(|item| item.name == pending.name)
                && pending.shapes.is_some()
            {
                held.clone_from(rebuilt);
            }
            let mut down = String::new();
            if let Some((undo, undone)) = undone {
                match undone {
                    Ok(rebuild) => {
                        steps.function_bodies |= rebuild.routines;
                        down = rebuild.sql;
                        steps.note(format!("{object}: {}", undo.why));
                        for key in rebuild.left_empty {
                            steps.note(format!(
                                "{key}: recreated WITH NO DATA by the down SQL's rebuild of {object}, since a \
                                 materialized view it reads holds no rows; refresh it once that one does"
                            ));
                        }
                    }
                    Err(reason) => steps
                        .down_manual
                        .push(ManualChange { object: object.clone(), reason: format!("{}: {reason}", undo.refused) }),
                }
            }
            match result {
                Ok(rebuild) => {
                    steps.function_bodies |= rebuild.routines;
                    steps.add(Phase::RecreateEnum, rebuild.sql, down);
                    steps.note(format!("{object}: {}", pending.why));
                    for key in rebuild.left_empty {
                        steps.note(format!(
                            "{key}: recreated WITH NO DATA by the rebuild of {object}, since a materialized view it \
                             reads holds no rows here; refresh it once that one does"
                        ));
                    }
                }
                Err(reason) => steps.manual(object.clone(), format!("{}; {reason}", pending.refused)),
            }
        }
    }

    /// Why the rebuild of composite type `pending` (`shapes`) cannot be
    /// generated, if it cannot: in `schema` (the database at the rebuild,
    /// as the down SQL finds it again), a definition on what holds the type
    /// (a domain's check or default; a table's default, generated
    /// expression, constraint, index, trigger or policy) names the type (a
    /// `ROW(...)::type` maps attributes by position) or an attribute only
    /// one side has: the migration adds it before the rebuild, or the
    /// down SQL's rebuild back creates it again with the other attributes.
    /// Also when something other than a view or routine is created after
    /// the rebuild (`after`), or something created before it needs such.
    fn composite_conflict(
        &self,
        schema: &DatabaseSchema,
        pending: &PendingRebuild,
        shapes: &CompositeShapes,
        after: &BTreeSet<String>,
    ) -> Option<String> {
        if let Some(reason) = nulls_refused(schema, shapes) {
            return Some(reason);
        }
        if let Some(key) = after.iter().find(|key| !is_view_key(key) && !key.starts_with("function ")) {
            return Some(format!("{key} needs what is created after the rebuild; change it by hand"));
        }
        let dependencies = render::creation_dependencies(self.desired);
        if let Some((key, _)) = dependencies
            .iter()
            .find(|(key, needs)| !after.contains(*key) && needs.iter().any(|need| after.contains(need)))
        {
            return Some(format!(
                "{key} needs a view or routine created after the rebuild (it reads the type); change it by hand"
            ));
        }
        // An index, trigger or policy (whose needs are kept apart) the
        // migration adds before the rebuild cannot call one either.
        let parts = self
            .desired
            .tables
            .iter()
            .map(|table| (format!("table {}", table.name), &table.parts_depend_on))
            .chain(self.desired.views.iter().map(|view| (view_key(view), &view.parts_depend_on)));
        for (key, needs) in parts {
            if !after.contains(&key) && needs.iter().any(|need| after.contains(need)) {
                return Some(format!(
                    "an index, trigger or policy of {key} needs a view or routine created after the rebuild (it \
                     reads the type); change it by hand"
                ));
            }
        }
        let one_side: Vec<String> = shapes
            .before
            .iter()
            .filter(|attribute| !shapes.after.iter().any(|other| other.name == attribute.name))
            .chain(
                shapes.after.iter().filter(|attribute| !shapes.before.iter().any(|other| other.name == attribute.name)),
            )
            .map(|attribute| quote::identifier(&attribute.name))
            .collect();
        // A typed `NULL` (as PostgreSQL writes a `CASE` without `ELSE`)
        // holds no attributes.
        let null_spellings = [
            format!("NULL::{}", pending.name.sql()),
            format!(
                "NULL::{}.{}",
                quote::identifier_ignoring_keywords(&pending.name.schema),
                quote::identifier_ignoring_keywords(&pending.name.name)
            ),
        ];
        // An attribute whose type or collation changes: a definition the
        // migration does not change reads it validly on both sides; a new
        // or changed one is added before the rebuild (and re-parsed after
        // the rebuild back), so it may read it only with the new type.
        let retyped: Vec<String> = shapes
            .after
            .iter()
            .filter(|attribute| {
                shapes.before.iter().any(|other| {
                    other.name == attribute.name
                        && (other.data_type != attribute.data_type || other.collation != attribute.collation)
                })
            })
            .map(|attribute| quote::identifier(&attribute.name))
            .collect();
        let unchanged: BTreeSet<&str> = self
            .current
            .domains
            .iter()
            .flat_map(|domain| {
                domain
                    .constraints
                    .iter()
                    .map(|constraint| constraint.definition.as_str())
                    .chain(domain.default.as_deref())
            })
            .chain(self.current.tables.iter().flat_map(|table| {
                table
                    .columns
                    .iter()
                    .flat_map(|column| {
                        column
                            .default
                            .as_deref()
                            .into_iter()
                            .chain(column.generated.as_ref().map(|generated| generated.expression.as_str()))
                    })
                    .chain(table.constraints.iter().map(|constraint| constraint.definition.as_str()))
                    .chain(table.indexes.iter().chain(&table.triggers).map(|statement| statement.definition.as_str()))
                    .chain(
                        table
                            .policies
                            .iter()
                            .flat_map(|policy| policy.using.as_deref().into_iter().chain(policy.with_check.as_deref())),
                    )
            }))
            .collect();
        let names = |text: &str| {
            let cleaned = null_spellings.iter().fold(text.to_owned(), |text, spelling| text.replace(spelling, "NULL"));
            mentions(&cleaned, &pending.name.name)
                || one_side.iter().any(|name| mentions(&cleaned, name))
                || (!unchanged.contains(text) && retyped.iter().any(|name| mentions(&cleaned, name)))
        };
        // What holds the type, and every definition naming it or reading
        // what holds it (a policy's subquery, a cast to it on any table).
        let holders = TypesBuiltOn::of(schema, &pending.key).built_on;
        let holder_names: Vec<&str> = schema
            .domains
            .iter()
            .map(|domain| (format!("domain {}", domain.name), &domain.name))
            .chain(schema.composite_types.iter().map(|composite| (format!("type {}", composite.name), &composite.name)))
            .chain(schema.tables.iter().map(|table| (format!("table {}", table.name), &table.name)))
            .filter(|(key, _)| holders.contains(key))
            .map(|(_, name)| name.name.as_str())
            .collect();
        let breaks = |holder: bool, text: &str| {
            names(text) && (holder || holder_names.iter().any(|name| mentions(text, &quote::identifier(name))))
        };
        let mut naming: Vec<String> = Vec::new();
        for domain in &schema.domains {
            let holder = holders.contains(&format!("domain {}", domain.name));
            if domain.constraints.iter().any(|constraint| breaks(holder, &constraint.definition))
                || domain.default.as_deref().is_some_and(|default| breaks(holder, default))
            {
                naming.push(format!("domain {}", domain.name));
            }
        }
        for table in &schema.tables {
            let holder = holders.contains(&format!("table {}", table.name));
            let mut expressions = table
                .columns
                .iter()
                .flat_map(|column| {
                    column.default.iter().chain(column.generated.iter().map(|generated| &generated.expression))
                })
                .chain(table.constraints.iter().map(|constraint| &constraint.definition))
                .chain(table.indexes.iter().chain(&table.triggers).map(|statement| &statement.definition))
                .chain(table.policies.iter().flat_map(|policy| policy.using.iter().chain(&policy.with_check)));
            if expressions.any(|expression| breaks(holder, expression)) {
                naming.push(format!("table {}", table.name));
            }
        }
        (!naming.is_empty()).then(|| {
            format!(
                "{} name the type or an attribute only one side has, which the rebuild cannot order around; change \
                 it by hand",
                naming.join(", ")
            )
        })
    }

    /// Labels a direction lacks are added first (in place, committed before
    /// the rest may use them); when labels go away or change order, the type
    /// is rebuilt at the end of that direction.
    /// Whether the up SQL rebuilds the type (its SQL comes later).
    fn enum_labels(&self, steps: &mut Steps, current: &EnumType, desired: &EnumType) -> bool {
        let object = format!("enum {}", desired.name);
        for statement in label_additions(&desired.name, &current.labels, &desired.labels) {
            steps.add(Phase::AddEnumLabel, statement, "");
        }
        // Labels the up SQL removes are added back first by the down SQL;
        // when the rebuild is left to a person, it removes none.
        let mut removes_labels = false;
        if !adds_labels_only(&current.labels, &desired.labels) {
            // Whether it can be generated does not depend on which
            // materialized views hold rows ([`Differ::rebuild_enums`]).
            let in_database = self.schema_with_manual_changes_left();
            let later = self.later_files();
            let create = enum_create(&desired.name, &desired.labels);
            let change = TypeChange {
                schema: &in_database,
                key: &object,
                name: &desired.name,
                create: &create,
                after_columns: &[],
                later: Some(&later),
                server_major_version: self.current.server_major_version,
                allow_table_rewrite: self.allow_table_rewrite,
                shapes: None,
            };
            match recreate_type(&change) {
                Ok(_) => removes_labels = true,
                Err(reason) => steps.manual(object.clone(), format!("labels removed or reordered; {reason}")),
            }
        }
        if removes_labels {
            steps.down_first.extend(label_additions(&current.name, &desired.labels, &current.labels));
        }
        if !adds_labels_only(&desired.labels, &current.labels) {
            // `original` is the schema before the migration, which the down
            // SQL has restored when it gets here.
            self.rebuild_down(
                steps,
                &PendingRebuild {
                    key: object,
                    name: current.name.clone(),
                    create: enum_create(&current.name, &current.labels),
                    after_columns: Vec::new(),
                    why: "the down SQL rebuilds the type with its old labels; rows holding a new label make it fail"
                        .to_owned(),
                    refused: "the down SQL cannot remove the new labels".to_owned(),
                    shapes: None,
                    undo: None,
                },
            );
        }
        removes_labels
    }

    /// The down SQL's rebuild of `rebuild`'s type as it was, last (once the
    /// originals are restored), from the original schema.
    fn rebuild_down(&self, steps: &mut Steps, rebuild: &PendingRebuild) {
        let change = TypeChange {
            schema: self.original,
            key: &rebuild.key,
            name: &rebuild.name,
            create: &rebuild.create,
            after_columns: &rebuild.after_columns,
            later: None,
            server_major_version: self.current.server_major_version,
            allow_table_rewrite: self.allow_table_rewrite,
            shapes: rebuild.shapes.as_ref(),
        };
        let object = &rebuild.key;
        match recreate_type(&change) {
            Ok(result) => {
                steps.function_bodies |= result.routines;
                steps.add_down(Phase::AddEnumLabel, result.sql);
                steps.note(format!("{object}: {}", rebuild.why));
                for key in result.left_empty {
                    steps.note(format!(
                        "{key}: recreated WITH NO DATA by the down SQL's rebuild of {object}, since a materialized \
                         view it reads holds no rows; refresh it once that one does"
                    ));
                }
            }
            Err(reason) => steps
                .down_manual
                .push(ManualChange { object: object.clone(), reason: format!("{}: {reason}", rebuild.refused) }),
        }
    }

    /// The desired schema with what is left to a person still as it is:
    /// what the database has at the end of the main up file, where the
    /// enum rebuild runs. Tables, columns, domains and composite types
    /// dropped by hand are still there (less the foreign keys dropped
    /// because a key they use goes), so are column types and generated
    /// expressions changed by hand, composite types whose attributes
    /// change other than at the end (rebuilt there), domains whose base type or collation changes by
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
        // Attributes dropped, changed or reordered are as they were until
        // the type is rebuilt (only ones added at the end change in place).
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

    /// Domains; returns those the up SQL rebuilds ([`Differ::rebuild_types`]).
    fn domains(&self, steps: &mut Steps) -> Vec<PendingRebuild> {
        let mut rebuilds = Vec::new();
        for desired in &self.desired.domains {
            let key = format!("domain {}", desired.name);
            match self.current.domains.iter().find(|current| current.name == desired.name) {
                None => self.create_object(steps, &key, format!("DROP DOMAIN {};", desired.name.sql())),
                Some(current) => {
                    // A change PostgreSQL cannot make in place (a base type
                    // or collation; a check or NOT NULL added while an
                    // array or composite type holds it) rebuilds it as an
                    // enum is rebuilt, in that direction.
                    let both = [self.current, self.desired];
                    let up_rebuilds = domain_needs_rebuild(&both, current, desired);
                    let down_rebuilds = domain_needs_rebuild(&both, desired, current);
                    domain_changes(steps, current, desired, Directions { up: !up_rebuilds, down: !down_rebuilds });
                    let created = |schema: &DatabaseSchema| {
                        schema
                            .domains
                            .iter()
                            .find(|domain| domain.name == desired.name)
                            .map(|domain| domain_without_unvalidated(domain, &[]))
                    };
                    if up_rebuilds {
                        match created(self.desired) {
                            Some((create, after_columns)) => rebuilds.push(PendingRebuild {
                                key: key.clone(),
                                name: desired.name.clone(),
                                create,
                                after_columns,
                                why: "it changes in a way PostgreSQL cannot make in place, so the up SQL rebuilds \
                                      it; values its new definition refuses make it fail"
                                    .to_owned(),
                                refused: "its definition changes in a way PostgreSQL cannot make in place".to_owned(),
                                shapes: None,
                                undo: None,
                            }),
                            None => steps.manual(key.clone(), "its definition changes; change it by hand"),
                        }
                    }
                    if down_rebuilds {
                        match created(self.original) {
                            Some((create, after_columns)) => self.rebuild_down(
                                steps,
                                &PendingRebuild {
                                    key: key.clone(),
                                    name: current.name.clone(),
                                    create,
                                    after_columns,
                                    why: "the down SQL rebuilds it as it was; values its old definition refuses \
                                          make it fail"
                                        .to_owned(),
                                    refused: "the down SQL cannot change it back in place".to_owned(),
                                    shapes: None,
                                    undo: None,
                                },
                            ),
                            None => steps.down_manual.push(ManualChange {
                                object: key.clone(),
                                reason: "the down SQL cannot change it back; change it by hand".to_owned(),
                            }),
                        }
                    }
                }
            }
        }
        for current in &self.current.domains {
            if !self.desired.domains.iter().any(|desired| desired.name == current.name) {
                steps.manual(format!("domain {}", current.name), "dropped; drop it by hand once nothing uses it");
            }
        }
        rebuilds
    }

    /// Composite types; returns those the up SQL rebuilds
    /// ([`Differ::rebuild_types`]), in creation order (one built on another
    /// after it).
    fn composite_types(&self, steps: &mut Steps) -> Vec<PendingRebuild> {
        let mut rebuilds = Vec::new();
        let order = render::creation_keys(self.desired);
        let mut desired_types: Vec<&CompositeType> = self.desired.composite_types.iter().collect();
        desired_types.sort_by_key(|item| {
            let key = format!("type {}", item.name);
            order.iter().position(|object| *object == key)
        });
        for desired in desired_types {
            let key = format!("type {}", desired.name);
            let Some(current) = self.current.composite_types.iter().find(|current| current.name == desired.name) else {
                self.create_object(steps, &key, format!("DROP TYPE {};", desired.name.sql()));
                continue;
            };
            if current.attributes == desired.attributes {
                continue;
            }
            // Attributes added at the end are added in place (and dropped in
            // place by the down SQL); PostgreSQL cannot change an
            // attribute's type while a column uses the type, nor reorder
            // attributes, so other changes rebuild it as an enum is
            // rebuilt, converting its values attribute by attribute, in
            // that direction.
            let up_in_place = desired.attributes.starts_with(&current.attributes);
            let down_in_place = up_in_place || current.attributes.starts_with(&desired.attributes);
            composite_changes(steps, current, desired, Directions { up: up_in_place, down: down_in_place });
            if up_in_place {
                continue;
            }
            // The down SQL rebuilds it back in the same step, unless it
            // only adds attributes back (in place).
            let undo = (!down_in_place).then(|| {
                Box::new(PendingRebuild {
                    key: key.clone(),
                    name: current.name.clone(),
                    create: render::create_composite_type(current),
                    after_columns: Vec::new(),
                    why: format!("the down SQL rebuilds it as it was{}", attribute_losses(desired, current)),
                    refused: "the down SQL cannot change its attributes back in place".to_owned(),
                    shapes: Some(CompositeShapes {
                        before: desired.attributes.clone(),
                        after: current.attributes.clone(),
                    }),
                    undo: None,
                })
            });
            rebuilds.push(PendingRebuild {
                key: key.clone(),
                name: desired.name.clone(),
                create: render::create_composite_type(desired),
                after_columns: Vec::new(),
                why: format!(
                    "its attributes change in a way PostgreSQL cannot make in place, so the up SQL rebuilds it{}",
                    attribute_losses(current, desired)
                ),
                refused: "attributes dropped, changed or reordered".to_owned(),
                shapes: Some(CompositeShapes { before: current.attributes.clone(), after: desired.attributes.clone() }),
                undo,
            });
        }
        for current in &self.current.composite_types {
            if !self.desired.composite_types.iter().any(|desired| desired.name == current.name) {
                steps.manual(format!("type {}", current.name), "dropped; drop it by hand once nothing uses it");
            }
        }
        rebuilds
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
                            up: kept_create(
                                KeptObject::Routine(desired),
                                &kept_drop(
                                    KeptObject::Routine(current),
                                    &format!("{}\n{up}", render::drop_routine(current)),
                                ),
                            ),
                            down: kept_drop(KeptObject::Routine(desired), &render::drop_routine(desired)),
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
            LateUndo::Drop(kept_drop(KeptObject::Routine(function), &render::drop_routine(function)))
        } else {
            match self.with_column_renames(function) {
                Ok(definition) => LateUndo::Replace(statement_text(&definition)),
                Err(reason) => LateUndo::Manual(reason),
            }
        };
        // A replacement that dropped it (a changed header) restores what it
        // kept; otherwise nothing was saved and this does nothing.
        let original = kept_create(KeptObject::Routine(function), &statement_text(&self.original_definition(function)));
        Restore { original, late_undo }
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
                            foreign_key_checked(
                                &[self.current, self.original],
                                restored,
                                &add_constraint(original, restored),
                            ),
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
    fn objects_to_rebuild(
        &self,
        steps: &mut Steps,
        blocked: &BTreeSet<String>,
        readers: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let mut rebuilt = self.views_to_rebuild();
        // A routine changing that needs what reads a composite type rebuilt
        // (its new body may read a new attribute; its old one keeps what the
        // rebuild drops) is dropped first and created after the rebuild
        // ([`Steps::after_rebuild`]).
        for current in &self.current.functions {
            let key = format!("function {}", current.signature());
            if self.desired.functions.iter().any(|desired| {
                desired.signature() == current.signature()
                    && desired.definition != current.definition
                    && desired.depends_on.iter().chain(&current.depends_on).any(|need| readers.contains(need))
            }) {
                rebuilt.insert(key);
            }
        }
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
                steps.add(
                    Phase::DropView,
                    kept_drop(KeptObject::view(view), &drop_view(view)),
                    kept_create(KeptObject::view(original), &create_view_with_parts(original)),
                );
            } else if let Some(function) =
                self.current.functions.iter().find(|function| format!("function {}", function.signature()) == *key)
            {
                steps.add(
                    Phase::DropView,
                    kept_drop(KeptObject::Routine(function), &render::drop_routine(function)),
                    kept_create(KeptObject::Routine(function), &statement_text(&self.original_definition(function))),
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
                let kept = KeptObject::Routine(function);
                steps.creates.push(Creation::new(
                    key.clone(),
                    kept_create(kept, &create),
                    kept_drop(kept, &render::drop_routine(function)),
                ));
                continue;
            }
            let Some(view) = self.desired.views.iter().find(|view| view_key(view) == *key) else { continue };
            let existed = self.current.views.iter().any(|current| view_key(current) == *key);
            if !existed || rebuilt.contains(key) {
                if view.materialized {
                    created_empty.insert(key.clone());
                }
                let create = create_empty_view_with_parts(view);
                if existed {
                    let kept = KeptObject::view(view);
                    steps.creates.push(Creation::new(
                        key.clone(),
                        kept_create(kept, &create),
                        kept_drop(kept, &drop_view(view)),
                    ));
                } else {
                    steps.creates.push(Creation::new(key.clone(), create, drop_view(view)));
                }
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
    /// Generated columns whose expression is set aside (PostgreSQL 17+).
    generated: Vec<&'schema Column>,
}

impl EnumDependents<'_> {
    fn is_empty(&self) -> bool {
        self.policies.is_empty()
            && self.triggers.is_empty()
            && self.constraints.is_empty()
            && self.indexes.is_empty()
            && self.defaults.is_empty()
            && self.generated.is_empty()
    }
}

/// SQL turning enum `name` into one with `labels`, in `schema` (the schema
/// the database has, apart from the enum's labels, less what `later`
/// files of the migration add): what uses the type in a way that blocks
/// changing a column's type is dropped, the old type and the domains and
/// composite types built on it (directly or through each other) are
/// renamed, created again from their definitions (which then name the new
/// types), the columns move to the new types through text, the old types
/// are dropped, and what was dropped is created again. Rows holding a label
/// `labels` lacks make it fail. An error says why it cannot be generated.
fn recreate_type(change: &TypeChange<'_>) -> Result<EnumRebuild, String> {
    let TypeChange {
        schema,
        key,
        name,
        create: root_create,
        after_columns: root_after_columns,
        later,
        server_major_version,
        allow_table_rewrite,
        shapes,
    } = *change;
    let mut after_columns: Vec<String> = root_after_columns.to_vec();
    let key = key.to_owned();
    let root_keyword = if key.starts_with("domain ") { "DOMAIN" } else { "TYPE" };
    // The domains and composite types built on the enum, directly or
    // through each other, in creation order: rebuilt with it.
    let order = render::creation_keys(schema);
    let mut changing: BTreeSet<String> = BTreeSet::from([key.clone()]);
    loop {
        let before = changing.len();
        for domain in &schema.domains {
            if domain.depends_on.iter().any(|need| changing.contains(need)) {
                changing.insert(format!("domain {}", domain.name));
            }
        }
        for composite in &schema.composite_types {
            if composite.depends_on.iter().any(|need| changing.contains(need)) {
                changing.insert(format!("type {}", composite.name));
            }
        }
        if changing.len() == before {
            break;
        }
    }
    let derived: Vec<(String, QualifiedName)> = order
        .iter()
        .filter(|object| *object != &key && changing.contains(*object))
        .filter_map(|object| {
            let name = schema
                .domains
                .iter()
                .map(|domain| (format!("domain {}", domain.name), &domain.name))
                .chain(
                    schema
                        .composite_types
                        .iter()
                        .map(|composite| (format!("type {}", composite.name), &composite.name)),
                )
                .find(|(other, _)| other == object)
                .map(|(_, name)| name.clone())?;
            Some((object.clone(), name))
        })
        .collect();
    let mut users: Vec<String> = Vec::new();
    let names: Vec<&QualifiedName> = std::iter::once(name).chain(derived.iter().map(|(_, name)| name)).collect();
    // `ALTER DOMAIN` or `ALTER TYPE`, `DROP DOMAIN` or `DROP TYPE`, as `names`.
    let kinds: Vec<&str> = std::iter::once(root_keyword)
        .chain(derived.iter().map(|(object, _)| if object.starts_with("domain ") { "DOMAIN" } else { "TYPE" }))
        .collect();
    // As the server prints a type: an older one does not quote a name that
    // became a keyword later.
    let spellings_of = |name: &QualifiedName| -> [String; 2] {
        [
            name.sql(),
            format!(
                "{}.{}",
                quote::identifier_ignoring_keywords(&name.schema),
                quote::identifier_ignoring_keywords(&name.name)
            ),
        ]
    };
    let spellings: BTreeSet<String> = names.iter().flat_map(|name| spellings_of(name)).collect();
    let uses_type = |column: &Column| {
        let element = column.data_type.strip_suffix("[]").unwrap_or(&column.data_type);
        spellings.contains(element)
    };
    let mentions = |definition: &str| names.iter().any(|name| mentions(definition, &name.name));
    // A column's value converted to its new type (the old one renamed
    // aside): through the casts of a composite type's rebuild, else
    // through text.
    let moved_value = |column: &Column| -> String {
        let name = quote::identifier(&column.name);
        if !uses_type(column) {
            name
        } else if shapes.is_some() {
            format!("{name}::{}", column.data_type)
        } else {
            let text = if column.data_type.ends_with("[]") { "text[]" } else { "text" };
            format!("{name}::{text}::{}", column.data_type)
        }
    };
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
    // Tables with a column of the types: a policy elsewhere may read them in
    // a subquery, and a function body may depend on them.
    // A partition's columns are its root table's (the model lists them on
    // the root only), and `ALTER COLUMN ... TYPE` on the root changes them.
    let changing_columns = |table: &Table| -> Vec<String> {
        root_table(schema, table)
            .map(|root| {
                root.columns.iter().filter(|column| uses_type(column)).map(|column| column.name.clone()).collect()
            })
            .unwrap_or_default()
    };
    let enum_tables: Vec<&Table> = schema.tables.iter().filter(|table| !changing_columns(table).is_empty()).collect();
    // Views and routines dropped and created again: those on the types or
    // on those tables (a `BEGIN ATOMIC` body reading them), and those on
    // them (views on views, routines calling routines or reading views).
    let starts: BTreeSet<String> =
        enum_tables.iter().map(|table| format!("table {}", table.name)).chain(changing.iter().cloned()).collect();
    let reach = |starts: &BTreeSet<String>| -> BTreeSet<String> { reach_views_and_routines(schema, starts, &mentions) };
    let rebuilt = reach(&starts);
    let needs_rebuilt = |needs: &[String]| needs.iter().any(|need| rebuilt.contains(need));
    // Tables PostgreSQL cannot change in place: a partition key using the
    // types (or calling a rebuilt routine), a generated column before
    // PostgreSQL 17 or of a domain. Their partition trees are rewritten
    // when that is allowed, else left to a person.
    let mut rewritten_roots: BTreeSet<QualifiedName> = BTreeSet::new();
    for table in &schema.tables {
        let mut reasons: Vec<String> = Vec::new();
        let has_column = !changing_columns(table).is_empty();
        for column in &table.columns {
            let calls = needs_rebuilt(render::needs_of(&table.defaults_depend_on, &column.name));
            let Some(generated) = &column.generated else { continue };
            if !(has_column || mentions(&generated.expression) || calls) {
                continue;
            }
            let element = column.data_type.strip_suffix("[]").unwrap_or(&column.data_type);
            let of_domain = derived
                .iter()
                .any(|(object, name)| object.starts_with("domain ") && spellings_of(name).iter().any(|s| s == element));
            if server_major_version < 17 || of_domain {
                reasons.push(format!(
                    "generated column {}.{} (its expression can be set aside from PostgreSQL 17 on, not for a domain)",
                    table.name,
                    quote::identifier(&column.name)
                ));
            }
        }
        // `ALTER COLUMN ... TYPE` on a partitioned table reaches its
        // partitions; PostgreSQL refuses it for a column of the key.
        if let Some(partition_key) = &table.partition_key
            && (mentions(partition_key)
                || needs_rebuilt(&table.own_depends_on)
                || changing_columns(table)
                    .iter()
                    .any(|column| self::mentions(partition_key, &quote::identifier(column))))
        {
            reasons.push(format!(
                "the partition key of {} (PostgreSQL cannot change the type of a partition key column)",
                table.name
            ));
        }
        if reasons.is_empty() {
            continue;
        }
        match root_table(schema, table).filter(|_| allow_table_rewrite) {
            Some(root) => {
                rewritten_roots.insert(root.name.clone());
            }
            None => users.extend(reasons),
        }
    }
    // A rewritten table (and its partitions) is dropped: what reads it is
    // rebuilt too.
    let rewritten: Vec<&Table> = schema
        .tables
        .iter()
        .filter(|table| root_table(schema, table).is_some_and(|root| rewritten_roots.contains(&root.name)))
        .collect();
    let rewritten_keys: BTreeSet<String> = rewritten.iter().map(|table| format!("table {}", table.name)).collect();
    let rebuilt =
        if rewritten.is_empty() { rebuilt } else { reach(&starts.iter().chain(&rewritten_keys).cloned().collect()) };
    let reads_enum_table = |expression: &str| {
        mentions(expression)
            || enum_tables.iter().chain(&rewritten).any(|table| self::mentions(expression, &table.name.name))
    };
    let rebuilt_views: Vec<&View> = schema.views.iter().filter(|view| rebuilt.contains(&view_key(view))).collect();
    let rebuilt_functions: Vec<&super::Function> = schema
        .functions
        .iter()
        .filter(|function| rebuilt.contains(&format!("function {}", function.signature())))
        .collect();
    // The rebuilt routines and views a definition names (by name, as an
    // index, trigger or policy keeps no per-part needs): what it needs.
    let named_rebuilt = |definition: &str| -> Vec<String> {
        rebuilt_functions
            .iter()
            .filter(|function| self::mentions(definition, &function.name.name))
            .map(|function| format!("function {}", function.signature()))
            .chain(
                rebuilt_views
                    .iter()
                    .filter(|view| self::mentions(definition, &view.name.name))
                    .map(|view| view_key(view)),
            )
            .collect()
    };
    let needs_rebuilt = |needs: &[String]| needs.iter().any(|need| rebuilt.contains(need));
    // A domain whose check or default calls a rebuilt routine: those are
    // dropped and added again around it (rebuild items, below), unless the
    // domain is rebuilt itself (created before the routines) or an array
    // or composite type holds it (PostgreSQL refuses to add the check).
    let mut domain_parts: Vec<(&Domain, Option<&super::DomainConstraint>)> = Vec::new();
    for domain in &schema.domains {
        let key = format!("domain {}", domain.name);
        let calling: Vec<&super::DomainConstraint> = domain
            .constraints
            .iter()
            .filter(|constraint| needs_rebuilt(render::needs_of(&domain.constraints_depend_on, &constraint.name)))
            .collect();
        let default_calls = domain.default.is_some() && needs_rebuilt(&domain.default_depends_on);
        if calling.is_empty() && !default_calls {
            continue;
        }
        // (One rebuilt itself is created without them, before the routines.)
        if !calling.is_empty() && held_in_containers(schema, &key) {
            users.push(format!("domain {} (a check or its default calls a routine the rebuild drops)", domain.name));
            continue;
        }
        domain_parts.extend(calling.into_iter().map(|constraint| (domain, Some(constraint))));
        if default_calls {
            domain_parts.push((domain, None));
        }
    }
    let mut tables: Vec<(&Table, EnumDependents<'_>)> = Vec::new();
    for table in &schema.tables {
        // A rewritten table comes back whole.
        if rewritten_keys.contains(&format!("table {}", table.name)) {
            continue;
        }
        let has_column = !changing_columns(table).is_empty();
        let mut dependents = EnumDependents::default();
        for policy in &table.policies {
            let expressions: Vec<&String> = policy.using.iter().chain(&policy.with_check).collect();
            if has_column
                || expressions
                    .iter()
                    .any(|expression| reads_enum_table(expression) || !named_rebuilt(expression).is_empty())
            {
                dependents.policies.push(policy);
            }
        }
        dependents.triggers.extend(table.triggers.iter().filter(|trigger| {
            has_column || mentions(&trigger.definition) || !named_rebuilt(&trigger.definition).is_empty()
        }));
        // On a table with a column of the types, a check, exclusion
        // constraint or index may compare its columns without naming the
        // types; PostgreSQL then cannot re-parse it while they change type.
        dependents.constraints.extend(table.constraints.iter().filter(|constraint| {
            let calls = needs_rebuilt(render::needs_of(&table.constraints_depend_on, &constraint.name));
            let blocks = match constraint.kind {
                ConstraintKind::Check | ConstraintKind::Exclusion => {
                    has_column || mentions(&constraint.definition) || calls
                }
                ConstraintKind::ForeignKey => joins_enum_columns(table, constraint),
                _ => calls,
            };
            blocks && !added_later_constraint(table, constraint)
        }));
        dependents.indexes.extend(table.indexes.iter().filter(|index| {
            (has_column || mentions(&index.definition) || !named_rebuilt(&index.definition).is_empty())
                && !added_later_index(table, index)
        }));
        for column in &table.columns {
            let calls = needs_rebuilt(render::needs_of(&table.defaults_depend_on, &column.name));
            // A generated column cannot stay while a column it reads (on
            // its own table) changes type, nor name the old type, nor call
            // a routine that is dropped: from PostgreSQL 17 on its
            // expression is set aside meanwhile (a column of a domain needs
            // a cast PostgreSQL ignores for domains).
            // (One that cannot was found above.)
            if column.generated.as_ref().is_some_and(|generated| has_column || mentions(&generated.expression) || calls)
            {
                dependents.generated.push(column);
            } else if calls || (!uses_type(column) && column.default.as_deref().is_some_and(&mentions)) {
                // (A column of the types otherwise has its default dropped
                // and set again around its move.)
                dependents.defaults.push(column);
            }
        }
        if has_column || !dependents.is_empty() {
            tables.push((table, dependents));
        }
    }
    // PostgreSQL refuses to change a column type of a table whose row type
    // a column elsewhere uses (and a rewrite could not drop it either).
    for (table, _) in tables.iter().filter(|(table, _)| !changing_columns(table).is_empty()) {
        let users_of_row = row_type_users(schema, &table.name);
        if !users_of_row.is_empty() {
            users.push(format!("table {} (its row type is the type of {})", table.name, users_of_row.join(", ")));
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
    // What is dropped and created again, each with what it needs among
    // them: dropped in reverse dependency order, created in dependency
    // order (a check calling a routine, a routine needing a constraint, a
    // policy reading a view).
    let mut items: Vec<RebuildItem> = Vec::new();
    for object in order.iter().filter(|object| rebuilt.contains(*object)) {
        if let Some(view) = rebuilt_views.iter().find(|view| view_key(view) == *object) {
            items.push(RebuildItem {
                key: object.clone(),
                needs: view.depends_on.clone(),
                drop: kept_drop(KeptObject::view(view), &drop_view(view)),
                create: kept_create(KeptObject::view(view), &create_empty_view_with_parts(view)),
            });
        } else if let Some(function) =
            rebuilt_functions.iter().find(|function| format!("function {}", function.signature()) == *object)
        {
            let Some(create) = render::create_statement(schema, object) else {
                return Err(format!("{object} cannot be created again; rebuild it by hand"));
            };
            items.push(RebuildItem {
                key: object.clone(),
                needs: function.depends_on.clone(),
                drop: kept_drop(KeptObject::Routine(function), &render::drop_routine(function)),
                create: kept_create(KeptObject::Routine(function), &create),
            });
        }
    }
    let part_items_start = items.len();
    for (domain, constraint) in &domain_parts {
        let name = domain.name.sql();
        match constraint {
            Some(constraint) => items.push(RebuildItem {
                key: format!("domain constraint {}.{}", domain.name, quote::identifier(&constraint.name)),
                needs: render::needs_of(&domain.constraints_depend_on, &constraint.name).to_vec(),
                drop: format!("ALTER DOMAIN {name} DROP CONSTRAINT {};", quote::identifier(&constraint.name)),
                create: format!(
                    "ALTER DOMAIN {name} ADD CONSTRAINT {} {};",
                    quote::identifier(&constraint.name),
                    constraint.definition
                ),
            }),
            None => {
                if let Some(default) = &domain.default {
                    items.push(RebuildItem {
                        key: format!("domain default {}", domain.name),
                        needs: domain.default_depends_on.clone(),
                        drop: format!("ALTER DOMAIN {name} DROP DEFAULT;"),
                        create: format!("ALTER DOMAIN {name} SET DEFAULT {default};"),
                    });
                }
            }
        }
    }
    for (table, dependents) in &tables {
        let relation = table.name.sql();
        for column in &dependents.defaults {
            if let Some(default) = &column.default {
                let alter = format!("ALTER TABLE {relation} ALTER COLUMN {}", quote::identifier(&column.name));
                items.push(RebuildItem {
                    key: format!("column default {}.{}", table.name, quote::identifier(&column.name)),
                    needs: render::needs_of(&table.defaults_depend_on, &column.name).to_vec(),
                    drop: format!("{alter} DROP DEFAULT;"),
                    create: format!("{alter} SET DEFAULT {default};"),
                });
            }
        }
        for column in &dependents.generated {
            if let Some(generated) = &column.generated {
                let alter = format!("ALTER TABLE {relation} ALTER COLUMN {}", quote::identifier(&column.name));
                items.push(RebuildItem {
                    key: format!("generated column {}.{}", table.name, quote::identifier(&column.name)),
                    needs: render::needs_of(&table.defaults_depend_on, &column.name).to_vec(),
                    drop: format!("{alter} SET EXPRESSION AS (NULL::{});", column.data_type),
                    create: format!("{alter} SET EXPRESSION AS ({});", generated.expression),
                });
            }
        }
        for index in &dependents.indexes {
            // `ON ONLY` would leave a partitioned table's index invalid.
            let mut create = create_index(table.partition_key.as_ref().map(|_| &table.name), &index.definition);
            // Dropping the index the replica identity uses leaves the table
            // without one (PostgreSQL keeps no name): set it again.
            if let Some(identity @ super::ReplicaIdentity::Index { name }) = &table.replica_identity
                && &index.name == name
            {
                create.push('\n');
                create.push_str(&render::set_replica_identity(&table.name, Some(identity)));
            }
            let comment = KeptComment { keyword: "INDEX", table: &table.name, name: &index.name };
            items.push(RebuildItem {
                key: format!("index {}", QualifiedName::new(table.name.schema.clone(), &index.name)),
                needs: named_rebuilt(&index.definition),
                drop: comment_kept_drop(
                    comment,
                    &format!("DROP INDEX {};", QualifiedName::new(table.name.schema.clone(), &index.name).sql()),
                ),
                create: comment_kept_create(comment, &create),
            });
        }
    }
    // Foreign keys after the other constraints and the indexes (one may
    // reference a key they make).
    let keys: Vec<String> = items.iter().skip(part_items_start).map(|item| item.key.clone()).collect();
    for foreign_keys in [false, true] {
        for (table, dependents) in &tables {
            for constraint in dependents
                .constraints
                .iter()
                .filter(|constraint| (constraint.kind == ConstraintKind::ForeignKey) == foreign_keys)
            {
                let mut needs = render::needs_of(&table.constraints_depend_on, &constraint.name).to_vec();
                if foreign_keys {
                    needs.extend(keys.iter().cloned());
                    needs.extend(tables.iter().flat_map(|(other, others)| {
                        others.constraints.iter().filter(|other| other.kind != ConstraintKind::ForeignKey).map(
                            move |other_constraint| {
                                format!("constraint {}.{}", other.name, quote::identifier(&other_constraint.name))
                            },
                        )
                    }));
                }
                let comment = KeptComment { keyword: "CONSTRAINT", table: &table.name, name: &constraint.name };
                items.push(RebuildItem {
                    key: format!("constraint {}.{}", table.name, quote::identifier(&constraint.name)),
                    needs,
                    drop: comment_kept_drop(
                        comment,
                        &format!(
                            "ALTER TABLE {} DROP CONSTRAINT {};",
                            table.name.sql(),
                            quote::identifier(&constraint.name)
                        ),
                    ),
                    create: comment_kept_create(
                        comment,
                        &foreign_key_checked(&[schema], constraint, &add_constraint(table, constraint)),
                    ),
                });
            }
        }
    }
    for (table, dependents) in &tables {
        let relation = table.name.sql();
        for trigger in &dependents.triggers {
            let comment = KeptComment { keyword: "TRIGGER", table: &table.name, name: &trigger.name };
            items.push(RebuildItem {
                key: format!("trigger {}.{}", table.name, quote::identifier(&trigger.name)),
                needs: named_rebuilt(&trigger.definition),
                drop: comment_kept_drop(
                    comment,
                    &format!("DROP TRIGGER {} ON {relation};", quote::identifier(&trigger.name)),
                ),
                create: comment_kept_create(comment, &create_trigger(&table.name, trigger)),
            });
        }
        for policy in &dependents.policies {
            let comment = KeptComment { keyword: "POLICY", table: &table.name, name: &policy.name };
            items.push(RebuildItem {
                key: format!("policy {}.{}", table.name, quote::identifier(&policy.name)),
                needs: policy.using.iter().chain(&policy.with_check).flat_map(|text| named_rebuilt(text)).collect(),
                drop: comment_kept_drop(
                    comment,
                    &format!("DROP POLICY {} ON {relation};", quote::identifier(&policy.name)),
                ),
                create: comment_kept_create(comment, &create_policy(table, policy)),
            });
        }
    }
    // Rewritten tables: each partition tree one item, its foreign keys (and
    // those referencing it) items of their own, added once both ends exist.
    let mut reserved: BTreeSet<QualifiedName> = BTreeSet::new();
    for root in schema.tables.iter().filter(|table| rewritten_roots.contains(&table.name)) {
        let tree: Vec<&Table> = order
            .iter()
            .filter_map(|object| rewritten.iter().find(|table| format!("table {}", table.name) == *object))
            .filter(|table| root_table(schema, table).is_some_and(|other| other.name == root.name))
            .copied()
            .collect();
        let tree_keys: BTreeSet<String> = tree.iter().map(|table| format!("table {}", table.name)).collect();
        let needs: Vec<String> = tree
            .iter()
            .flat_map(|table| table.depends_on.iter().chain(&table.parts_depend_on))
            .filter(|need| !tree_keys.contains(*need))
            .cloned()
            .collect();
        let rewrite = rewrite_table(schema, &tree, &mut reserved, &moved_value);
        items.push(RebuildItem {
            key: format!("table {}", root.name),
            needs,
            drop: rewrite.drop,
            create: rewrite.create,
        });
        for table in &tree {
            for constraint in
                table.constraints.iter().filter(|constraint| constraint.kind == ConstraintKind::ForeignKey)
            {
                let mut needs = vec![format!("table {}", root.name)];
                needs.extend(foreign_key(&constraint.definition).map(|key| format!("table {}", key.table)));
                needs.extend(items.iter().skip(part_items_start).map(|item| item.key.clone()));
                // Dropped first: the old table's key may hold on to an index
                // the rebuild drops.
                let comment = KeptComment { keyword: "CONSTRAINT", table: &table.name, name: &constraint.name };
                items.push(RebuildItem {
                    key: format!("constraint {}.{}", table.name, quote::identifier(&constraint.name)),
                    needs,
                    drop: comment_kept_drop(
                        comment,
                        &format!(
                            "ALTER TABLE {} DROP CONSTRAINT {};",
                            table.name.sql(),
                            quote::identifier(&constraint.name)
                        ),
                    ),
                    create: comment_kept_create(
                        comment,
                        &foreign_key_checked(&[schema], constraint, &add_constraint(table, constraint)),
                    ),
                });
            }
        }
    }
    // Foreign keys of other tables referencing a rewritten one.
    for table in schema.tables.iter().filter(|table| !rewritten_keys.contains(&format!("table {}", table.name))) {
        for constraint in table.constraints.iter().filter(|constraint| constraint.kind == ConstraintKind::ForeignKey) {
            let Some(key) = foreign_key(&constraint.definition) else { continue };
            let Some(referenced) = rewritten.iter().find(|rewritten| rewritten.name == key.table) else { continue };
            let Some(root) = root_table(schema, referenced) else { continue };
            let comment = KeptComment { keyword: "CONSTRAINT", table: &table.name, name: &constraint.name };
            items.push(RebuildItem {
                key: format!("constraint {}.{}", table.name, quote::identifier(&constraint.name)),
                needs: vec![format!("table {}", root.name)],
                drop: comment_kept_drop(
                    comment,
                    &format!(
                        "ALTER TABLE {} DROP CONSTRAINT {};",
                        table.name.sql(),
                        quote::identifier(&constraint.name)
                    ),
                ),
                create: comment_kept_create(
                    comment,
                    &foreign_key_checked(&[schema], constraint, &add_constraint(table, constraint)),
                ),
            });
        }
    }
    // An object listed twice (a foreign key both rekeyed and referencing a
    // rewritten table) is dropped and created once, as listed last (after
    // the rewritten table).
    let mut seen: BTreeSet<String> = BTreeSet::new();
    items.reverse();
    items.retain(|item| seen.insert(item.key.clone()));
    items.reverse();
    let items = in_dependency_order(items);
    let mut sql: Vec<String> =
        items.iter().rev().map(|item| item.drop.clone()).filter(|drop| !drop.is_empty()).collect();
    // The old types step aside; the new ones take their names, so their
    // definitions (naming each other) name the new ones.
    let mut old_names: Vec<QualifiedName> = Vec::new();
    for (renamed, kind) in names.iter().zip(&kinds) {
        sql.push(KeptObject::Type { name: renamed, keyword: kind }.save());
        let old = free_type_name(schema, renamed, &reserved);
        let old_name = QualifiedName::new(renamed.schema.clone(), &old);
        sql.push(format!("ALTER {kind} {} RENAME TO {};", renamed.sql(), quote::identifier(&old)));
        reserved.insert(old_name.clone());
        old_names.push(old_name);
    }
    sql.push(kept_create(KeptObject::Type { name, keyword: root_keyword }, root_create));
    for (object, derived_name) in &derived {
        let Some(mut create) = render::create_statement(schema, object) else {
            return Err(format!("{object} cannot be created again; rebuild it by hand"));
        };
        // Without the check and default calling rebuilt routines, which
        // are added once those exist.
        let parts: Vec<&Option<&super::DomainConstraint>> = domain_parts
            .iter()
            .filter(|(domain, _)| format!("domain {}", domain.name) == *object)
            .map(|(_, part)| part)
            .collect();
        if let Some(domain) = schema.domains.iter().find(|domain| format!("domain {}", domain.name) == *object) {
            let calling: Vec<&str> =
                parts.iter().filter_map(|part| part.map(|calling| calling.name.as_str())).collect();
            let mut created = domain.clone();
            if parts.iter().any(|part| part.is_none()) {
                created.default = None;
            }
            let (domain_create, later) = domain_without_unvalidated(&created, &calling);
            create = domain_create;
            after_columns.extend(later);
        }
        if !render::parts_added_later(schema, object).is_empty() {
            return Err(format!("{object} is in a dependency cycle; rebuild it by hand"));
        }
        let keyword = if object.starts_with("domain ") { "DOMAIN" } else { "TYPE" };
        sql.push(kept_create(KeptObject::Type { name: derived_name, keyword }, &create));
    }
    // A composite type's values convert attribute by attribute, by name,
    // through a cast from each old composite type to its new one (arrays,
    // domains over them and the composite types holding them follow it);
    // other values through text.
    let mut conversions: Vec<Conversion> = Vec::new();
    if let Some(shapes) = shapes {
        for (index, ((new, old), kind)) in names.iter().zip(&old_names).zip(&kinds).enumerate() {
            if *kind != "TYPE" {
                continue;
            }
            let attributes = if index == 0 {
                shapes.clone()
            } else {
                let Some(composite) = schema.composite_types.iter().find(|composite| &composite.name == *new) else {
                    continue;
                };
                CompositeShapes { before: composite.attributes.clone(), after: composite.attributes.clone() }
            };
            let conversion = conversion_cast(index, old, new, &attributes);
            sql.push(conversion.create.clone());
            conversions.push(conversion);
        }
    }
    // A generated column of the types cannot move `USING` an expression:
    // an assignment cast through text from each old type lets PostgreSQL
    // convert it; its expression (set aside already) then names the new
    // type, and the casts go before the old types.
    let generated_of_types: Vec<(&Table, &Column)> = tables
        .iter()
        .flat_map(|(table, _)| {
            table
                .columns
                .iter()
                .filter(|column| column.generated.is_some() && uses_type(column))
                .map(move |column| (*table, column))
        })
        .collect();
    // (A composite type's conversion is such a cast already.)
    let casts: Vec<(QualifiedName, &QualifiedName)> = names
        .iter()
        .zip(&old_names)
        .zip(&kinds)
        .filter(|_| shapes.is_none())
        .filter(|(_, kind)| **kind == "TYPE")
        .filter(|((new, _), _)| {
            generated_of_types.iter().any(|(_, column)| {
                let element = column.data_type.strip_suffix("[]").unwrap_or(&column.data_type);
                spellings_of(new).iter().any(|spelling| spelling == element)
            })
        })
        .map(|((new, old), _)| (old.clone(), *new))
        .collect();
    for (old, new) in &casts {
        sql.push(format!("CREATE CAST ({} AS {}) WITH INOUT AS ASSIGNMENT;", old.sql(), new.sql()));
    }
    for (table, dependents) in &tables {
        for column in table.columns.iter().filter(|column| uses_type(column)) {
            let alter = format!("ALTER TABLE {} ALTER COLUMN {}", table.name.sql(), quote::identifier(&column.name));
            if column.generated.is_some() {
                sql.push(format!("{alter} TYPE {};", column.data_type));
                sql.push(format!("{alter} SET EXPRESSION AS (NULL::{});", column.data_type));
                continue;
            }
            // A default calling a rebuilt routine is a rebuild item.
            let default = column
                .default
                .as_ref()
                .filter(|_| !dependents.defaults.iter().any(|listed| listed.name == column.name));
            if default.is_some() {
                sql.push(format!("{alter} DROP DEFAULT;"));
            }
            sql.push(format!("{alter} TYPE {} USING {};", column.data_type, moved_value(column)));
            if let Some(default) = default {
                sql.push(format!("{alter} SET DEFAULT {default};"));
            }
        }
    }
    // Checks added `NOT VALID`, once the columns have moved.
    sql.extend(after_columns);
    // What was dropped comes back (a rewritten table copies its rows from
    // the old one, which still has the old types, then drops it).
    sql.extend(items.iter().map(|item| item.create.clone()));
    for (old, new) in &casts {
        sql.push(format!("DROP CAST ({} AS {});", old.sql(), new.sql()));
    }
    sql.extend(conversions.iter().map(|conversion| conversion.drop.clone()));
    // The old types, those built on others first.
    for (old_name, kind) in old_names.iter().zip(&kinds).rev() {
        sql.push(format!("DROP {kind} {};", old_name.sql()));
    }
    // Materialized views come back empty and are filled once all are
    // there, each after those it reads, as at the end of a migration; one
    // that held no rows stays so.
    let recreated: BTreeSet<String> =
        rebuilt_views.iter().filter(|view| view.materialized).map(|view| view_key(view)).collect();
    let unfilled: BTreeSet<String> = schema
        .views
        .iter()
        .filter(|view| view.materialized && !view.populated)
        .map(view_key)
        .filter(|key| !recreated.contains(key))
        .collect();
    let refreshes = render::refreshes(schema, &recreated, &unfilled);
    sql.extend(refreshes.statements);
    Ok(EnumRebuild { sql: sql.join("\n"), left_empty: refreshes.left_empty, routines: !rebuilt_functions.is_empty() })
}

/// Created at the start of a file that keeps an object's owner, privileges
/// and comments ([`KeptObject`]); dropped when the file's transaction ends.
const KEPT_TABLE: &str = "CREATE TEMPORARY TABLE sqlx_schema_kept (object text, column_name text, owner text, acl \
                          aclitem[], description text, name text) ON COMMIT DROP;";

/// An object the generated SQL drops and creates again, whose owner,
/// privileges and comments (not part of the schema model) it keeps at run
/// time: [`KeptObject::save`] before the drop records them in a temporary
/// table of the transaction ([`KEPT_TABLE`], created at the start of the
/// file), [`KeptObject::restore`] after the creation
/// applies them to the new object (exactly: what it grants by default is
/// revoked first). Nothing is restored for an object saved by no earlier
/// statement of the transaction.
#[derive(Clone, Copy)]
enum KeptObject<'schema> {
    /// A table, view or materialized view (`keyword`: `TABLE`, `VIEW`,
    /// `MATERIALIZED VIEW`), with its columns' privileges and comments.
    Relation {
        name: &'schema QualifiedName,
        keyword: &'static str,
    },
    Routine(&'schema super::Function),
    /// A type or domain (`keyword`: `TYPE`, `DOMAIN`).
    Type {
        name: &'schema QualifiedName,
        keyword: &'static str,
    },
}

impl KeptObject<'_> {
    /// For a table.
    fn table(table: &Table) -> KeptObject<'_> {
        KeptObject::Relation { name: &table.name, keyword: "TABLE" }
    }

    /// For a view or materialized view.
    fn view(view: &View) -> KeptObject<'_> {
        KeptObject::Relation { name: &view.name, keyword: if view.materialized { "MATERIALIZED VIEW" } else { "VIEW" } }
    }

    /// How the temporary table names it.
    fn key(&self) -> String {
        match self {
            KeptObject::Relation { name, .. } => format!("relation {name}"),
            KeptObject::Routine(function) => format!("routine {}", function.signature()),
            KeptObject::Type { name, .. } => format!("type {name}"),
        }
    }

    /// The object's SQL name (with argument types for a routine), its
    /// catalog, OID expression, owner, ACL columns and `acldefault` kind.
    fn catalog(&self) -> (String, &'static str, String, &'static str, &'static str, &'static str) {
        match self {
            KeptObject::Relation { name, .. } => (
                name.sql(),
                "pg_class",
                format!("{}::regclass", quote::literal(&name.sql())),
                "relowner",
                "relacl",
                "r",
            ),
            KeptObject::Routine(function) => {
                let signature = format!("{}({})", function.name.sql(), function.argument_types);
                let oid = format!("{}::regprocedure", quote::literal(&signature));
                (signature, "pg_proc", oid, "proowner", "proacl", "f")
            }
            KeptObject::Type { name, .. } => {
                (name.sql(), "pg_type", format!("{}::regtype", quote::literal(&name.sql())), "typowner", "typacl", "T")
            }
        }
    }

    /// The keyword of `ALTER ... OWNER TO` and `COMMENT ON`.
    fn keyword(&self) -> &'static str {
        match self {
            KeptObject::Relation { keyword, .. } | KeptObject::Type { keyword, .. } => keyword,
            KeptObject::Routine(function) => match function.kind {
                super::RoutineKind::Function => "FUNCTION",
                super::RoutineKind::Procedure => "PROCEDURE",
            },
        }
    }

    /// Records the owner, privileges and comments (before the drop).
    fn save(&self) -> String {
        let (_, catalog, oid, owner, acl, _) = self.catalog();
        let key = quote::literal(&self.key());
        let mut sql = format!(
            "DELETE FROM pg_temp.sqlx_schema_kept WHERE object = {key};\n\
             INSERT INTO pg_temp.sqlx_schema_kept\n\
             SELECT {key}, NULL, {owner}::regrole::text, {acl}, pg_catalog.obj_description(oid, '{catalog}')\n\
             FROM pg_catalog.{catalog} WHERE oid = {oid}"
        );
        if let KeptObject::Relation { .. } = self {
            sql.push_str(&format!(
                "\nUNION ALL\n\
                 SELECT {key}, attname, NULL, attacl, pg_catalog.col_description(attrelid, attnum)\n\
                 FROM pg_catalog.pg_attribute WHERE attrelid = {oid} AND attnum > 0 AND NOT attisdropped\n\
                 AND (attacl IS NOT NULL OR pg_catalog.col_description(attrelid, attnum) IS NOT NULL)"
            ));
        }
        sql.push(';');
        sql
    }

    /// Applies what [`KeptObject::save`] recorded to the new object (after
    /// its creation): its privileges exactly, column privileges and
    /// comments (of the columns it still has: a rebuilt view may have
    /// others), and last its owner (grants made by the migration's role
    /// then pass to that owner, as `ALTER ... OWNER TO` moves them).
    fn restore(&self) -> String {
        let (target, catalog, oid, owner, acl, kind) = self.catalog();
        let key = quote::literal(&self.key());
        let keyword = self.keyword();
        let grant_keyword = match self {
            KeptObject::Relation { .. } => "TABLE",
            KeptObject::Routine(_) => "ROUTINE",
            KeptObject::Type { .. } => "TYPE",
        };
        let target = quote::literal(&target);
        let grantee = "CASE WHEN privilege.grantee = 0 THEN 'PUBLIC' ELSE privilege.grantee::regrole::text END";
        let grantable = "CASE WHEN privilege.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END";
        format!(
            "DO $sqlx_schema_kept$\n\
             DECLARE\n    kept record;\n    privilege record;\n    current_owner oid;\n\
             BEGIN\n\
             \x20   IF pg_catalog.to_regclass('pg_temp.sqlx_schema_kept') IS NULL THEN\n\
             \x20       RETURN;\n\
             \x20   END IF;\n\
             \x20   SELECT {owner} INTO current_owner FROM pg_catalog.{catalog} WHERE oid = {oid};\n\
             \x20   FOR kept IN SELECT * FROM pg_temp.sqlx_schema_kept WHERE object = {key} LOOP\n\
             \x20       IF kept.column_name IS NULL THEN\n\
             \x20           IF kept.acl IS DISTINCT FROM (SELECT {acl} FROM pg_catalog.{catalog} WHERE oid = {oid}) THEN\n\
             \x20               FOR privilege IN SELECT * FROM pg_catalog.aclexplode(coalesce((SELECT {acl} FROM pg_catalog.{catalog} WHERE oid = {oid}), pg_catalog.acldefault('{kind}', current_owner))) LOOP\n\
             \x20                   EXECUTE format('REVOKE ALL ON {grant_keyword} %s FROM %s', {target}, {grantee});\n\
             \x20               END LOOP;\n\
             \x20               FOR privilege IN SELECT * FROM pg_catalog.aclexplode(coalesce(kept.acl, pg_catalog.acldefault('{kind}', kept.owner::regrole))) LOOP\n\
             \x20                   EXECUTE format('GRANT %s ON {grant_keyword} %s TO %s%s', privilege.privilege_type, {target}, {grantee}, {grantable});\n\
             \x20               END LOOP;\n\
             \x20           END IF;\n\
             \x20           IF kept.description IS NOT NULL THEN\n\
             \x20               EXECUTE format('COMMENT ON {keyword} %s IS %L', {target}, kept.description);\n\
             \x20           END IF;\n\
             \x20           IF kept.owner::regrole <> current_owner THEN\n\
             \x20               EXECUTE format('ALTER {keyword} %s OWNER TO %s', {target}, kept.owner);\n\
             \x20           END IF;\n\
             \x20       ELSIF EXISTS (SELECT 1 FROM pg_catalog.pg_attribute WHERE attrelid = {oid} AND attname = kept.column_name AND attnum > 0 AND NOT attisdropped) THEN\n\
             \x20           FOR privilege IN SELECT * FROM pg_catalog.aclexplode(kept.acl) LOOP\n\
             \x20               EXECUTE format('GRANT %s (%I) ON TABLE %s TO %s%s', privilege.privilege_type, kept.column_name, {target}, {grantee}, {grantable});\n\
             \x20           END LOOP;\n\
             \x20           IF kept.description IS NOT NULL THEN\n\
             \x20               EXECUTE format('COMMENT ON COLUMN %s.%I IS %L', {target}, kept.column_name, kept.description);\n\
             \x20           END IF;\n\
             \x20       END IF;\n\
             \x20   END LOOP;\n\
             END\n\
             $sqlx_schema_kept$;"
        )
    }
}

/// A part of a table (a constraint, index, trigger or policy) the
/// generated SQL drops and creates again, whose comment it keeps as
/// [`KeptObject`] keeps an object's.
#[derive(Clone, Copy)]
struct KeptComment<'schema> {
    /// `CONSTRAINT`, `INDEX`, `TRIGGER` or `POLICY`.
    keyword: &'static str,
    table: &'schema QualifiedName,
    name: &'schema str,
}

impl KeptComment<'_> {
    fn key(&self) -> String {
        format!("comment {} {}.{}", self.keyword, self.table, quote::identifier(self.name))
    }

    /// Where the part is, as a catalog and a condition.
    fn catalog(&self) -> (&'static str, String) {
        let table = format!("{}::regclass", quote::literal(&self.table.sql()));
        let name = quote::literal(self.name);
        match self.keyword {
            "CONSTRAINT" => ("pg_constraint", format!("conrelid = {table} AND conname = {name}")),
            "TRIGGER" => ("pg_trigger", format!("tgrelid = {table} AND tgname = {name}")),
            "POLICY" => ("pg_policy", format!("polrelid = {table} AND polname = {name}")),
            _ => {
                let index = QualifiedName::new(self.table.schema.clone(), self.name).sql();
                ("pg_class", format!("oid = pg_catalog.to_regclass({})", quote::literal(&index)))
            }
        }
    }

    /// Records the comment (before the drop).
    fn save(&self) -> String {
        let (catalog, condition) = self.catalog();
        let key = quote::literal(&self.key());
        format!(
            "DELETE FROM pg_temp.sqlx_schema_kept WHERE object = {key};\n\
             INSERT INTO pg_temp.sqlx_schema_kept (object, description)\n\
             SELECT {key}, pg_catalog.obj_description(oid, '{catalog}') FROM pg_catalog.{catalog} WHERE {condition};"
        )
    }

    /// Sets the recorded comment on the new part (after its creation).
    fn restore(&self) -> String {
        let key = quote::literal(&self.key());
        let target = match self.keyword {
            "INDEX" => QualifiedName::new(self.table.schema.clone(), self.name).sql(),
            _ => format!("{} ON {}", quote::identifier(self.name), self.table.sql()),
        };
        format!(
            "DO $sqlx_schema_kept$\n\
             DECLARE\n    kept record;\n\
             BEGIN\n\
             \x20   IF pg_catalog.to_regclass('pg_temp.sqlx_schema_kept') IS NULL THEN\n\
             \x20       RETURN;\n\
             \x20   END IF;\n\
             \x20   FOR kept IN SELECT * FROM pg_temp.sqlx_schema_kept WHERE object = {key} AND description IS NOT NULL LOOP\n\
             \x20       EXECUTE format('COMMENT ON {} %s IS %L', {}, kept.description);\n\
             \x20   END LOOP;\n\
             END\n\
             $sqlx_schema_kept$;",
            self.keyword,
            quote::literal(&target)
        )
    }
}

/// `drop` of a part created again later, after saving its comment.
fn comment_kept_drop(part: KeptComment<'_>, drop: &str) -> String {
    format!("{}\n{drop}", part.save())
}

/// `create` of a part dropped earlier, then its comment.
fn comment_kept_create(part: KeptComment<'_>, create: &str) -> String {
    format!("{create}\n{}", part.restore())
}

/// `sql` adding or validating `constraint`, run with the referenced
/// table's forced row security lifted when it is a foreign key to a table
/// that forces it (in one of `schemas`): PostgreSQL checks the rows against
/// the referenced table as its owner, whom forced row security filters, so
/// a policy hiding rows from the owner would make the check fail. The
/// forcing is lifted only if it holds then, and set again right after.
fn foreign_key_checked(schemas: &[&DatabaseSchema], constraint: &super::Constraint, sql: &str) -> String {
    let forced = |table: &QualifiedName| {
        schemas
            .iter()
            .filter_map(|schema| schema.table(table))
            .any(|table| table.row_security.is_some_and(|security| security.forced))
    };
    let referenced = (constraint.kind == ConstraintKind::ForeignKey)
        .then(|| foreign_key(&constraint.definition))
        .flatten()
        .map(|key| key.table)
        .filter(|table| forced(table));
    let Some(referenced) = referenced else { return sql.to_owned() };
    let table = referenced.sql();
    format!(
        "DO $sqlx_schema_foreign_key$\n\
         DECLARE\n    forced boolean;\n\
         BEGIN\n\
         \x20   SELECT relforcerowsecurity INTO forced FROM pg_catalog.pg_class WHERE oid = {}::regclass;\n\
         \x20   IF forced THEN\n\
         \x20       EXECUTE {};\n\
         \x20   END IF;\n\
         \x20   EXECUTE {};\n\
         \x20   IF forced THEN\n\
         \x20       EXECUTE {};\n\
         \x20   END IF;\n\
         END\n\
         $sqlx_schema_foreign_key$;",
        quote::literal(&table),
        quote::literal(&format!("ALTER TABLE {table} NO FORCE ROW LEVEL SECURITY")),
        quote::literal(sql.trim_end().trim_end_matches(';')),
        quote::literal(&format!("ALTER TABLE {table} FORCE ROW LEVEL SECURITY"))
    )
}

/// `drop` of an object created again later, after saving what it keeps.
fn kept_drop(object: KeptObject<'_>, drop: &str) -> String {
    format!("{}\n{drop}", object.save())
}

/// `create` of an object dropped earlier, then what it kept.
fn kept_create(object: KeptObject<'_>, create: &str) -> String {
    format!("{create}\n{}", object.restore())
}

/// The views and routines (keys) whose needs reach `starts`, directly or
/// through each other (views on views, routines calling routines or
/// reading views); a materialized view also by its indexes (`mentions`
/// tells whether an index names the changing types).
fn reach_views_and_routines(
    schema: &DatabaseSchema,
    starts: &BTreeSet<String>,
    mentions: &dyn Fn(&str) -> bool,
) -> BTreeSet<String> {
    let mut reached: BTreeSet<String> = BTreeSet::new();
    loop {
        let before = reached.len();
        let needs_reached = |needs: &[String]| needs.iter().any(|need| starts.contains(need) || reached.contains(need));
        // A materialized view's indexes count too (created again with it).
        let views: Vec<String> = schema
            .views
            .iter()
            .filter(|view| {
                needs_reached(&view.depends_on)
                    || needs_reached(&view.parts_depend_on)
                    || view.indexes.iter().any(|index| mentions(&index.definition))
            })
            .map(view_key)
            .collect();
        let functions: Vec<String> = schema
            .functions
            .iter()
            .filter(|function| needs_reached(&function.depends_on))
            .map(|function| format!("function {}", function.signature()))
            .collect();
        reached.extend(views);
        reached.extend(functions);
        if reached.len() == before {
            return reached;
        }
    }
}

/// The SQL rewriting a table PostgreSQL cannot change in place for an enum
/// rebuild ([`SchemaDiff::allow_table_rewrite`]).
struct TableRewrite {
    /// Keeps its owner, privileges and comments, releases the sequences it
    /// owns and renames it (with its partitions) aside, before the types
    /// change.
    drop: String,
    /// Creates it again (with the new types), copies the rows, drops the
    /// old one and adds its constraints (not foreign keys), indexes,
    /// triggers, row security, policies and replica identity, owns its
    /// sequences again and restores what it kept.
    create: String,
}

/// [`TableRewrite`] of the partition tree `tree` (root first, each
/// partition after its parent); the old names are reserved in `reserved`.
/// `moved_value` is a column's value converted to its new type.
fn rewrite_table(
    schema: &DatabaseSchema,
    tree: &[&Table],
    reserved: &mut BTreeSet<QualifiedName>,
    moved_value: &dyn Fn(&Column) -> String,
) -> TableRewrite {
    let Some(root) = tree.first() else { return TableRewrite { drop: String::new(), create: String::new() } };

    let owned: Vec<(&super::Sequence, &Table)> = schema
        .sequences
        .iter()
        .filter_map(|sequence| {
            let owner = sequence.owned_by.as_ref()?;
            tree.iter().find(|table| table.name == owner.table).map(|table| (sequence, *table))
        })
        .collect();
    // The comments of its parts (foreign keys are items of their own).
    let comments: Vec<KeptComment<'_>> = tree
        .iter()
        .flat_map(|table| {
            let constraints =
                table.constraints.iter().filter(|constraint| constraint.kind != ConstraintKind::ForeignKey).map(
                    |constraint| KeptComment { keyword: "CONSTRAINT", table: &table.name, name: &constraint.name },
                );
            let indexes = table.indexes.iter().map(|index| KeptComment {
                keyword: "INDEX",
                table: &table.name,
                name: &index.name,
            });
            let triggers = table.triggers.iter().map(|trigger| KeptComment {
                keyword: "TRIGGER",
                table: &table.name,
                name: &trigger.name,
            });
            let policies = table.policies.iter().map(|policy| KeptComment {
                keyword: "POLICY",
                table: &table.name,
                name: &policy.name,
            });
            constraints.chain(indexes).chain(triggers).chain(policies)
        })
        .collect();
    let mut drop: Vec<String> = tree.iter().map(|table| KeptObject::table(table).save()).collect();
    drop.extend(comments.iter().map(KeptComment::save));
    drop.extend(owned.iter().map(|(sequence, _)| format!("ALTER SEQUENCE {} OWNED BY NONE;", sequence.name.sql())));
    let mut old_names: Vec<QualifiedName> = Vec::new();
    for table in tree {
        let old = QualifiedName::new(table.name.schema.clone(), free_type_name(schema, &table.name, reserved));
        drop.push(format!("ALTER TABLE {} RENAME TO {};", table.name.sql(), quote::identifier(&old.name)));
        reserved.insert(old.clone());
        old_names.push(old);
    }
    let old_root = old_names.first().map_or_else(|| root.name.clone(), Clone::clone);
    // An identity column's sequence (named by PostgreSQL) steps aside, so
    // the new one can take its name; its privileges and comment are kept.
    let identities: Vec<&Column> = root.columns.iter().filter(|column| column.identity.is_some()).collect();
    let mut create: Vec<String> = identities
        .iter()
        .map(|column| {
            let key = quote::literal(&format!("identity {}.{}", root.name, quote::identifier(&column.name)));
            format!(
                "DO $sqlx_schema_identity$\n\
                 DECLARE\n    identity regclass := pg_catalog.pg_get_serial_sequence({}, {})::regclass;\n\
                 BEGIN\n\
                 \x20   DELETE FROM pg_temp.sqlx_schema_kept WHERE object = {key};\n\
                 \x20   INSERT INTO pg_temp.sqlx_schema_kept (object, acl, description, name)\n\
                 \x20   SELECT {key}, relacl, pg_catalog.obj_description(oid, 'pg_class'), relname\n\
                 \x20   FROM pg_catalog.pg_class WHERE oid = identity;\n\
                 \x20   EXECUTE format('ALTER SEQUENCE %s RENAME TO %I', identity, 'sqlx_schema_old_' || identity::oid);\n\
                 END\n\
                 $sqlx_schema_identity$;",
                quote::literal(&old_root.sql()),
                quote::literal(&column.name)
            )
        })
        .collect();
    create.extend(tree.iter().map(|table| render::create_table(table, &BTreeSet::new())));
    // Every row, through the root (rows go to the new partitions): with
    // row security off on the old one, whose policies would otherwise
    // filter the copy (for its owner too, when forced) and lose rows; a
    // generated column is computed again, an identity column keeps its
    // values.
    create.push(format!("ALTER TABLE {} NO FORCE ROW LEVEL SECURITY, DISABLE ROW LEVEL SECURITY;", old_root.sql()));
    let copied: Vec<&Column> = root.columns.iter().filter(|column| column.generated.is_none()).collect();
    let names: Vec<String> = copied.iter().map(|column| quote::identifier(&column.name)).collect();
    let values: Vec<String> = copied.iter().map(|column| moved_value(column)).collect();
    let overriding = if root
        .columns
        .iter()
        .any(|column| column.identity.as_ref().is_some_and(|identity| identity.kind == super::IdentityKind::Always))
    {
        " OVERRIDING SYSTEM VALUE"
    } else {
        ""
    };
    create.push(format!(
        "INSERT INTO {} ({}){overriding} SELECT {} FROM {};",
        root.name.sql(),
        names.join(", "),
        values.join(", "),
        old_root.sql()
    ));
    // An identity column's sequence goes on where the old one was.
    for column in root.columns.iter().filter(|column| column.identity.is_some()) {
        let column_literal = quote::literal(&column.name);
        create.push(format!(
            "SELECT pg_catalog.setval(pg_catalog.pg_get_serial_sequence({}, {column_literal}), \
             coalesce(sequence.last_value, sequence.start_value), sequence.last_value IS NOT NULL)\n\
             FROM pg_catalog.pg_sequences sequence\n\
             WHERE pg_catalog.format('%I.%I', sequence.schemaname, sequence.sequencename)\n\
             \x20   = pg_catalog.pg_get_serial_sequence({}, {column_literal});",
            quote::literal(&root.name.sql()),
            quote::literal(&old_root.sql())
        ));
    }
    create.push(format!("DROP TABLE {};", old_root.sql()));
    // The new identity sequences take the old names, privileges and
    // comments.
    for column in &identities {
        let key = quote::literal(&format!("identity {}.{}", root.name, quote::identifier(&column.name)));
        let grantee = "CASE WHEN privilege.grantee = 0 THEN 'PUBLIC' ELSE privilege.grantee::regrole::text END";
        let grantable = "CASE WHEN privilege.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END";
        create.push(format!(
            "DO $sqlx_schema_identity$\n\
             DECLARE\n    identity regclass := pg_catalog.pg_get_serial_sequence({}, {})::regclass;\n\
             \x20   kept record;\n    privilege record;\n    current_acl aclitem[];\n    current_owner oid;\n\
             BEGIN\n\
             \x20   SELECT * INTO kept FROM pg_temp.sqlx_schema_kept WHERE object = {key};\n\
             \x20   IF NOT FOUND THEN\n\
             \x20       RETURN;\n\
             \x20   END IF;\n\
             \x20   IF (SELECT relname FROM pg_catalog.pg_class WHERE oid = identity) <> kept.name THEN\n\
             \x20       EXECUTE format('ALTER SEQUENCE %s RENAME TO %I', identity, kept.name);\n\
             \x20   END IF;\n\
             \x20   SELECT relacl, relowner INTO current_acl, current_owner FROM pg_catalog.pg_class WHERE oid = identity;\n\
             \x20   IF kept.acl IS DISTINCT FROM current_acl THEN\n\
             \x20       FOR privilege IN SELECT * FROM pg_catalog.aclexplode(coalesce(current_acl, pg_catalog.acldefault('s', current_owner))) LOOP\n\
             \x20           EXECUTE format('REVOKE ALL ON SEQUENCE %s FROM %s', identity, {grantee});\n\
             \x20       END LOOP;\n\
             \x20       FOR privilege IN SELECT * FROM pg_catalog.aclexplode(coalesce(kept.acl, pg_catalog.acldefault('s', current_owner))) LOOP\n\
             \x20           EXECUTE format('GRANT %s ON SEQUENCE %s TO %s%s', privilege.privilege_type, identity, {grantee}, {grantable});\n\
             \x20       END LOOP;\n\
             \x20   END IF;\n\
             \x20   IF kept.description IS NOT NULL THEN\n\
             \x20       EXECUTE format('COMMENT ON SEQUENCE %s IS %L', identity, kept.description);\n\
             \x20   END IF;\n\
             END\n\
             $sqlx_schema_identity$;",
            quote::literal(&root.name.sql()),
            quote::literal(&column.name)
        ));
    }
    for table in tree {
        create.extend(
            table
                .constraints
                .iter()
                .filter(|constraint| constraint.kind != ConstraintKind::ForeignKey)
                .map(|constraint| add_constraint(table, constraint)),
        );
        create.extend(
            table
                .indexes
                .iter()
                .map(|index| create_index(table.partition_key.as_ref().map(|_| &table.name), &index.definition)),
        );
        if let Some(identity) = &table.replica_identity {
            create.push(render::set_replica_identity(&table.name, Some(identity)));
        }
        create.extend(table.triggers.iter().map(|trigger| create_trigger(&table.name, trigger)));
        create.extend(render::row_security(table));
        create.extend(table.policies.iter().map(|policy| create_policy(table, policy)));
    }
    for (sequence, table) in &owned {
        if let Some(owner) = &sequence.owned_by {
            create.push(format!(
                "ALTER SEQUENCE {} OWNED BY {}.{};",
                sequence.name.sql(),
                table.name.sql(),
                quote::identifier(&owner.column)
            ));
        }
    }
    create.extend(comments.iter().map(KeptComment::restore));
    create.extend(tree.iter().map(|table| KeptObject::table(table).restore()));
    TableRewrite { drop: drop.join("\n"), create: create.join("\n") }
}

/// The table at the root of `table`'s partitioning (`table` itself when it
/// is no partition); `None` when a parent is missing.
fn root_table<'schema>(schema: &'schema DatabaseSchema, table: &'schema Table) -> Option<&'schema Table> {
    let mut root = table;
    // A partition tree is far shallower; this only bounds a broken model.
    for _ in 0..64 {
        let Some(partition) = &root.partition_of else { return Some(root) };
        root = schema.table(&partition.parent)?;
    }
    None
}

/// A type the up SQL rebuilds at the end of the direction
/// ([`Differ::rebuild_types`]), or the down SQL ([`Differ::rebuild_down`]).
struct PendingRebuild {
    key: String,
    name: QualifiedName,
    /// Its `CREATE` statement as it becomes.
    create: String,
    /// What is added to it once the columns have moved.
    after_columns: Vec<String>,
    /// The note saying why and what makes it fail.
    why: String,
    /// What a person is left with when it cannot be generated.
    refused: String,
    /// A composite type's attributes before and after (its values are
    /// converted attribute by attribute, by name).
    shapes: Option<CompositeShapes>,
    /// The down SQL's rebuild back, in the same step (a composite type's:
    /// the down SQL runs it at the same point, before restoring what reads
    /// the type as it was).
    undo: Option<Box<PendingRebuild>>,
}

/// A composite type's attributes before and after a rebuild: each new
/// attribute takes the value of the old one of its name (cast to its new
/// type), or `NULL`.
#[derive(Clone)]
struct CompositeShapes {
    before: Vec<CompositeAttribute>,
    after: Vec<CompositeAttribute>,
}

/// `CREATE DOMAIN` of `domain` without its `NOT VALID` checks, and those
/// added after (once a rebuild has moved the columns: moving them through
/// the new domain would check the rows those checks were meant to skip).
/// `without` names checks left out altogether (added by rebuild items).
fn domain_without_unvalidated(domain: &Domain, without: &[&str]) -> (String, Vec<String>) {
    let mut created = domain.clone();
    created.constraints.retain(|constraint| {
        !constraint.definition.ends_with(" NOT VALID") && !without.contains(&constraint.name.as_str())
    });
    let later = domain
        .constraints
        .iter()
        .filter(|constraint| {
            constraint.definition.ends_with(" NOT VALID") && !without.contains(&constraint.name.as_str())
        })
        .map(|constraint| {
            format!(
                "ALTER DOMAIN {} ADD CONSTRAINT {} {};",
                domain.name.sql(),
                quote::identifier(&constraint.name),
                constraint.definition
            )
        })
        .collect();
    (render::create_domain(&created), later)
}

/// `CREATE TYPE ... AS ENUM` with `labels`.
fn enum_create(name: &QualifiedName, labels: &[String]) -> String {
    let listed: Vec<String> = labels.iter().map(|label| quote::literal(label)).collect();
    format!("CREATE TYPE {} AS ENUM ({});", name.sql(), listed.join(", "))
}

/// What [`recreate_type`] rebuilds, and where.
struct TypeChange<'schema> {
    /// The schema the database has then (apart from the type's change).
    schema: &'schema DatabaseSchema,
    /// The type's key (`enum public.mood`, `domain public.positive`).
    key: &'schema str,
    name: &'schema QualifiedName,
    /// Its `CREATE` statement as it becomes.
    create: &'schema str,
    /// What is added to it once the columns have moved.
    after_columns: &'schema [String],
    /// What later files of the migration add (the up SQL only).
    later: Option<&'schema LaterFiles<'schema>>,
    /// The major version of the server the migration runs on (0: unknown):
    /// a generated column's expression can be changed from PostgreSQL 17 on.
    server_major_version: u32,
    /// [`SchemaDiff::allow_table_rewrite`].
    allow_table_rewrite: bool,
    /// For a composite type: its attributes before and after. Its values,
    /// and those of the types built on it, then convert through casts
    /// mapping attributes by name ([`conversion_cast`]) instead of text.
    shapes: Option<&'schema CompositeShapes>,
}

/// A cast from a composite type renamed aside to the one replacing it, by
/// a temporary function mapping attributes by name ([`CompositeShapes`]):
/// `ALTER TABLE ... TYPE ... USING` then converts its values, in arrays,
/// in domains over it and in composite types holding it (whose own
/// conversions cast the attribute) too. An assignment cast, so a
/// generated column of the type changes type without `USING`.
struct Conversion {
    create: String,
    drop: String,
}

/// Why converting values from `shapes.before` to `shapes.after` fails, if
/// no attribute is kept: every value becomes a row of `NULL`s, which an
/// attribute of a `NOT NULL` domain (of `schema`) refuses.
fn nulls_refused(schema: &DatabaseSchema, shapes: &CompositeShapes) -> Option<String> {
    if shapes.after.iter().any(|attribute| shapes.before.iter().any(|before| before.name == attribute.name)) {
        return None;
    }
    let attribute = shapes.after.iter().find(|attribute| {
        schema.domains.iter().any(|domain| domain.not_null && spellings(&domain.name).contains(&attribute.data_type))
    })?;
    Some(format!(
        "no attribute is kept, so its values become rows of NULLs, which attribute {} (of a NOT NULL domain) \
         refuses; change it by hand",
        quote::identifier(&attribute.name)
    ))
}

/// How the server may print type `name` (an older one does not quote a name
/// that became a keyword later).
fn spellings(name: &QualifiedName) -> [String; 2] {
    [
        name.sql(),
        format!(
            "{}.{}",
            quote::identifier_ignoring_keywords(&name.schema),
            quote::identifier_ignoring_keywords(&name.name)
        ),
    ]
}

/// [`Conversion`] number `index` of the rebuild from `old` to `new`. The
/// new value is built field by field in PL/pgSQL: an assignment casts as
/// storing a value does (a value too long for a `varchar(n)` fails, where
/// an explicit `CAST` would cut it). The fields are always quoted (before
/// PostgreSQL 14 PL/pgSQL cannot assign to `value.by` and other words it
/// reserves). An attribute only the new type has stays unset (no `NOT NULL`
/// domain check), unless none is kept: then they are set to `NULL`, so a
/// row of `NULL`s stays a row.
fn conversion_cast(index: usize, old: &QualifiedName, new: &QualifiedName, shapes: &CompositeShapes) -> Conversion {
    let body = if shapes.after.is_empty() {
        format!("BEGIN RETURN ROW()::{}; END", new.sql())
    } else {
        let kept = |attribute: &CompositeAttribute| shapes.before.iter().any(|before| before.name == attribute.name);
        let none_kept = !shapes.after.iter().any(kept);
        let assignments: Vec<String> = shapes
            .after
            .iter()
            .filter_map(|attribute| {
                let field = quote::always(&attribute.name);
                if kept(attribute) {
                    Some(format!("sqlx_schema_value.{field} := ($1).{field};"))
                } else {
                    none_kept.then(|| format!("sqlx_schema_value.{field} := NULL;"))
                }
            })
            .collect();
        format!(
            "DECLARE sqlx_schema_value {}; BEGIN {} RETURN sqlx_schema_value; END",
            new.sql(),
            assignments.join(" ")
        )
    };
    let function = format!("pg_temp.sqlx_schema_convert_{index}({})", old.sql());
    Conversion {
        create: format!(
            "CREATE FUNCTION {function} RETURNS {} LANGUAGE plpgsql IMMUTABLE STRICT AS {};\n\
             CREATE CAST ({} AS {}) WITH FUNCTION {function} AS ASSIGNMENT;",
            new.sql(),
            quote::literal(&body),
            old.sql(),
            new.sql()
        ),
        drop: format!("DROP CAST ({} AS {});\nDROP FUNCTION {function};", old.sql(), new.sql()),
    }
}

/// The SQL rebuilding an enum ([`recreate_type`]), and the materialized
/// views it recreates that stay empty because one they read holds no rows.
struct EnumRebuild {
    sql: String,
    left_empty: Vec<String>,
    /// Whether it creates routines again (their bodies are not checked).
    routines: bool,
}

/// An object (or part of one) an enum rebuild drops and creates again.
struct RebuildItem {
    /// Its key, as [`DatabaseSchema::compare`] names it (a part: e.g.
    /// `policy public.t.p`).
    key: String,
    /// What it needs (keys); only those among the rebuilt items count.
    needs: Vec<String>,
    drop: String,
    create: String,
}

/// `items` in dependency order: each after the items it needs, otherwise in
/// the order given (also when the needs make a cycle).
fn in_dependency_order(items: Vec<RebuildItem>) -> Vec<RebuildItem> {
    let keys: BTreeSet<String> = items.iter().map(|item| item.key.clone()).collect();
    let mut placed: BTreeSet<String> = BTreeSet::new();
    let mut remaining = items;
    let mut ordered = Vec::new();
    while !remaining.is_empty() {
        let ready = remaining.iter().position(|item| {
            item.needs.iter().all(|need| *need == item.key || placed.contains(need) || !keys.contains(need))
        });
        let item = remaining.remove(ready.unwrap_or(0));
        placed.insert(item.key.clone());
        ordered.push(item);
    }
    ordered
}

/// A name for enum `name` while it is rebuilt: `<name>__old` (shortened to
/// fit 63 bytes at a character boundary), numbered when a type or relation
/// of its schema already has it.
fn free_type_name(schema: &DatabaseSchema, name: &QualifiedName, reserved: &BTreeSet<QualifiedName>) -> String {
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
        .chain(reserved)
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

/// Attributes added at the end of a composite type, added in place in the
/// directions that only add (the down SQL dropping them in place); the
/// other directions rebuild the type.
fn composite_changes(steps: &mut Steps, current: &CompositeType, desired: &CompositeType, directions: Directions) {
    let added_up = desired.attributes.strip_prefix(current.attributes.as_slice()).filter(|_| directions.up);
    let added_down = current.attributes.strip_prefix(desired.attributes.as_slice()).filter(|_| directions.down);
    let drop = |attribute: &CompositeAttribute| {
        format!("ALTER TYPE {} DROP ATTRIBUTE {};", desired.name.sql(), quote::identifier(&attribute.name))
    };
    let add = |attribute: &CompositeAttribute| {
        let mut definition = format!("{} {}", quote::identifier(&attribute.name), attribute.data_type);
        if let Some(collation) = &attribute.collation {
            definition.push_str(&format!(" COLLATE {collation}"));
        }
        format!("ALTER TYPE {} ADD ATTRIBUTE {definition};", desired.name.sql())
    };
    for attribute in added_up.unwrap_or_default() {
        steps.add_changing(
            Subject {
                object: format!("type {}", desired.name),
                adds: Some(Added::Part(quote::identifier(&attribute.name))),
            },
            Phase::AlterTable,
            add(attribute),
            drop(attribute),
        );
    }
    for attribute in added_down.unwrap_or_default() {
        steps.add_down(Phase::AlterTable, add(attribute));
    }
}

/// What a rebuild of a composite type from `from` to `to` loses: the values
/// of attributes dropped and those cast to another type (a note's end).
fn attribute_losses(from: &CompositeType, to: &CompositeType) -> String {
    let mut losses = String::new();
    let dropped: Vec<String> = from
        .attributes
        .iter()
        .filter(|attribute| !to.attributes.iter().any(|kept| kept.name == attribute.name))
        .map(|attribute| quote::identifier(&attribute.name))
        .collect();
    if !dropped.is_empty() {
        losses.push_str(&format!(
            "; the values of attribute(s) {} are dropped (a renamed attribute shows as dropped and added: move \
             values that must be kept in a migration code step)",
            dropped.join(", ")
        ));
    }
    let cast: Vec<String> = to
        .attributes
        .iter()
        .filter_map(|attribute| {
            let before = from.attributes.iter().find(|before| before.name == attribute.name)?;
            (before.data_type != attribute.data_type && !is_safe_widening(&before.data_type, &attribute.data_type))
                .then(|| {
                    format!("{} ({} to {})", quote::identifier(&attribute.name), before.data_type, attribute.data_type)
                })
        })
        .collect();
    if !cast.is_empty() {
        losses.push_str(&format!(
            "; the values of attribute(s) {} are converted to the new type as stored values are, which fails \
             for a value that does not convert or does not fit (convert those in a migration code step)",
            cast.join(", ")
        ));
    }
    losses
}

/// The directions in which a change is made in place (the other ones
/// rebuild the object).
#[derive(Clone, Copy)]
struct Directions {
    up: bool,
    down: bool,
}

/// Whether turning domain `from` into `to` cannot be done in place: its
/// base type or collation changes, or a check or `NOT NULL` is added
/// (PostgreSQL then checks every column of it, and refuses when a stored
/// column holds it in a container, [`held_in_containers`]) while one of
/// `schemas` (the schemas before and after: a container may be added in
/// the same migration) has such a column.
fn domain_needs_rebuild(schemas: &[&DatabaseSchema], from: &Domain, to: &Domain) -> bool {
    if from.base_type != to.base_type || from.collation != to.collation {
        return true;
    }
    // A check added `NOT VALID` is not checked against the rows, which
    // PostgreSQL allows in place.
    let adds_check = to
        .constraints
        .iter()
        .any(|constraint| !from.constraints.contains(constraint) && !constraint.definition.ends_with(" NOT VALID"))
        || (to.not_null && !from.not_null);
    let key = format!("domain {}", from.name);
    adds_check && schemas.iter().any(|schema| held_in_containers(schema, &key))
}

/// The types built on type `key` (keys: domains over it, composite types
/// and tables' row types with an attribute of it, transitively, `key`
/// included), and which of them hold it in a container (an array of a type
/// built on it, a composite type, a table's row type, a domain over such).
struct TypesBuiltOn {
    built_on: BTreeSet<String>,
    containers: BTreeSet<String>,
}

impl TypesBuiltOn {
    fn of(schema: &DatabaseSchema, key: &str) -> Self {
        let mut types = TypesBuiltOn { built_on: BTreeSet::from([key.to_owned()]), containers: BTreeSet::new() };
        loop {
            let before = (types.built_on.len(), types.containers.len());
            let names = type_names(schema, &types.built_on);
            let container_names = type_names(schema, &types.containers);
            let holds = |data_type: &str| match data_type.strip_suffix("[]") {
                Some(element) => names.contains(element),
                None => container_names.contains(data_type),
            };
            for domain in &schema.domains {
                let domain_key = format!("domain {}", domain.name);
                if domain.depends_on.iter().any(|need| types.built_on.contains(need)) {
                    types.built_on.insert(domain_key.clone());
                }
                if holds(&domain.base_type) {
                    types.containers.insert(domain_key);
                }
            }
            for composite in &schema.composite_types {
                if composite.depends_on.iter().any(|need| types.built_on.contains(need)) {
                    types.built_on.insert(format!("type {}", composite.name));
                    types.containers.insert(format!("type {}", composite.name));
                }
            }
            for table in &schema.tables {
                if table.columns.iter().any(|column| {
                    let element = column.data_type.strip_suffix("[]").unwrap_or(&column.data_type);
                    names.contains(element) || holds(&column.data_type)
                }) {
                    types.built_on.insert(format!("table {}", table.name));
                    types.containers.insert(format!("table {}", table.name));
                }
            }
            if (types.built_on.len(), types.containers.len()) == before {
                return types;
            }
        }
    }
}

/// The names (as `format_type` may print them) of the types `keys`.
fn type_names(schema: &DatabaseSchema, keys: &BTreeSet<String>) -> BTreeSet<String> {
    let spellings = |name: &QualifiedName| -> [String; 2] {
        [
            name.sql(),
            format!(
                "{}.{}",
                quote::identifier_ignoring_keywords(&name.schema),
                quote::identifier_ignoring_keywords(&name.name)
            ),
        ]
    };
    schema
        .domains
        .iter()
        .map(|domain| (format!("domain {}", domain.name), &domain.name))
        .chain(schema.composite_types.iter().map(|composite| (format!("type {}", composite.name), &composite.name)))
        .chain(schema.tables.iter().map(|table| (format!("table {}", table.name), &table.name)))
        .chain(schema.enums.iter().map(|enumeration| (format!("enum {}", enumeration.name), &enumeration.name)))
        .filter(|(object, _)| keys.contains(object))
        .flat_map(|(_, name)| spellings(name))
        .collect()
}

/// Whether a stored column (of a table or materialized view) holds type
/// `key` inside a container ([`TypesBuiltOn`]), which makes PostgreSQL
/// refuse to add a check or `NOT NULL` to it in place. A materialized
/// view's columns are not in the model: one that depends on a type built
/// on it counts (a plain column of the domain too: a needless rebuild, not
/// a failing one). A container no stored column uses does not count.
fn held_in_containers(schema: &DatabaseSchema, key: &str) -> bool {
    let types = TypesBuiltOn::of(schema, key);
    let names = type_names(schema, &types.built_on);
    let container_names = type_names(schema, &types.containers);
    let holds = |data_type: &str| match data_type.strip_suffix("[]") {
        Some(element) => names.contains(element),
        None => container_names.contains(data_type),
    };
    schema.tables.iter().any(|table| table.columns.iter().any(|column| holds(&column.data_type)))
        || schema.views.iter().filter(|view| view.materialized).any(|view| {
            // Its column types: a type built on it (not the tables it reads).
            view.depends_on.iter().any(|need| types.built_on.contains(need) && !need.starts_with("table "))
        })
}

/// The stored columns whose type holds table `table`'s row type (it, an
/// array of it, a type built on it): PostgreSQL then refuses to change the
/// type of any column of `table`.
fn row_type_users(schema: &DatabaseSchema, table: &QualifiedName) -> Vec<String> {
    let key = format!("table {table}");
    let types = TypesBuiltOn::of(schema, &key);
    let names = type_names(schema, &types.built_on);
    schema
        .tables
        .iter()
        .flat_map(|other| {
            other
                .columns
                .iter()
                .filter(|column| names.contains(column.data_type.strip_suffix("[]").unwrap_or(&column.data_type)))
                .map(move |column| format!("{}.{}", other.name, quote::identifier(&column.name)))
        })
        .collect()
}

fn domain_changes(steps: &mut Steps, current: &Domain, desired: &Domain, directions: Directions) {
    let name = desired.name.sql();
    if current.base_type != desired.base_type || current.collation != desired.collation {
        // Rebuilt in both directions.
        return;
    }
    // A change made in place in one direction only; the other rebuilds.
    let up = |sql: String| if directions.up { sql } else { String::new() };
    let down = |sql: String| if directions.down { sql } else { String::new() };
    if current.default != desired.default {
        let set = |default: &Option<String>| match default {
            Some(default) => format!("ALTER DOMAIN {name} SET DEFAULT {default};"),
            None => format!("ALTER DOMAIN {name} DROP DEFAULT;"),
        };
        steps.add_changing(
            Subject::new(format!("domain {}", desired.name)),
            Phase::CreateObject,
            up(set(&desired.default)),
            down(set(&current.default)),
        );
    }
    if current.not_null != desired.not_null {
        let set = |not_null: bool| format!("ALTER DOMAIN {name} {} NOT NULL;", if not_null { "SET" } else { "DROP" });
        steps.add(Phase::CreateObject, up(set(desired.not_null)), down(set(current.not_null)));
    }
    for constraint in &current.constraints {
        if !desired.constraints.contains(constraint) {
            steps.add(
                Phase::DropConstraint,
                up(format!("ALTER DOMAIN {name} DROP CONSTRAINT {};", quote::identifier(&constraint.name))),
                down(format!(
                    "ALTER DOMAIN {name} ADD CONSTRAINT {} {};",
                    quote::identifier(&constraint.name),
                    constraint.definition
                )),
            );
        }
    }
    for constraint in &desired.constraints {
        if !current.constraints.contains(constraint) {
            steps.add_changing(
                Subject::new(format!("domain {}", desired.name)),
                Phase::AddConstraint,
                up(format!(
                    "ALTER DOMAIN {name} ADD CONSTRAINT {} {};",
                    quote::identifier(&constraint.name),
                    constraint.definition
                )),
                // (When the up SQL rebuilds, or leaves that to a person, the
                // check may not be there.)
                down(format!(
                    "ALTER DOMAIN {name} DROP CONSTRAINT {}{};",
                    if directions.up { "" } else { "IF EXISTS " },
                    quote::identifier(&constraint.name)
                )),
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
                let schemas = [self.later.current, self.later.desired];
                steps.add(
                    phase,
                    format!("ALTER TABLE {table} DROP CONSTRAINT {};", quote::identifier(&constraint.name)),
                    foreign_key_checked(&schemas, restored, &add_constraint(original, restored)),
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
                    let schemas = [self.later.current, self.later.desired];
                    steps.add(
                        Phase::Validate,
                        foreign_key_checked(
                            &schemas,
                            constraint,
                            &format!(
                                "ALTER TABLE {table} VALIDATE CONSTRAINT {};",
                                quote::identifier(&constraint.name)
                            ),
                        ),
                        "",
                    );
                } else if self.later.adds_constraint(desired, constraint) {
                    // A foreign key to a unique index built concurrently: after it.
                    let schemas = [self.later.current, self.later.desired];
                    steps.add(
                        Phase::AddNotValid,
                        foreign_key_checked(&schemas, constraint, &add_constraint(desired, constraint)),
                        drop,
                    );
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
                    let schemas = [self.later.current, self.later.desired];
                    let added = foreign_key_checked(&schemas, constraint, &add_constraint(desired, constraint));
                    steps.add_changing(subject, phase, added, drop);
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

    #[test]
    fn a_composite_conversion_maps_attributes_by_name() {
        let attribute = |name: &str, data_type: &str| CompositeAttribute {
            name: name.to_owned(),
            data_type: data_type.to_owned(),
            collation: None,
        };
        let shapes = CompositeShapes {
            before: vec![attribute("width", "integer"), attribute("Note", "text"), attribute("height", "integer")],
            after: vec![attribute("height", "bigint"), attribute("depth", "integer"), attribute("width", "integer")],
        };
        let old = QualifiedName::new("shop".to_owned(), "dims__old");
        let new = QualifiedName::new("shop".to_owned(), "dims");
        let conversion = conversion_cast(2, &old, &new, &shapes);
        assert_eq!(
            conversion.create,
            "CREATE FUNCTION pg_temp.sqlx_schema_convert_2(shop.dims__old) RETURNS shop.dims LANGUAGE plpgsql \
             IMMUTABLE STRICT AS 'DECLARE sqlx_schema_value shop.dims; BEGIN sqlx_schema_value.\"height\" := \
             ($1).\"height\"; sqlx_schema_value.\"width\" := ($1).\"width\"; RETURN sqlx_schema_value; END';\n\
             CREATE CAST (shop.dims__old AS shop.dims) WITH FUNCTION pg_temp.sqlx_schema_convert_2(shop.dims__old) \
             AS ASSIGNMENT;"
        );
        assert_eq!(
            conversion.drop,
            "DROP CAST (shop.dims__old AS shop.dims);\nDROP FUNCTION pg_temp.sqlx_schema_convert_2(shop.dims__old);"
        );
    }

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
    fn an_enum_rebuild_refills_the_materialized_views_it_recreates_unless_they_held_no_rows() {
        let view = |name: &str, populated: bool, depends_on: &[&str]| View {
            name: QualifiedName::new("public", name),
            materialized: true,
            definition: " SELECT person.mood\n   FROM public.person;".to_owned(),
            populated,
            options: Vec::new(),
            indexes: Vec::new(),
            replica_identity: None,
            triggers: Vec::new(),
            depends_on: depends_on.iter().map(|need| (*need).to_owned()).collect(),
            parts_depend_on: Vec::new(),
        };
        let on_person = ["table public.person", "enum public.mood"];
        // `unfilled` holds no rows in the database, though the desired
        // schema (whose flag is not compared) says it does; `reader` reads
        // `outside`, which holds no rows and is not rebuilt.
        let with_labels = |labels: &[&str], unfilled_populated: bool| DatabaseSchema {
            enums: vec![EnumType {
                name: QualifiedName::new("public", "mood"),
                labels: labels.iter().map(|label| (*label).to_owned()).collect(),
            }],
            tables: vec![{
                let mut person = table("person", vec![column("mood", "public.mood")]);
                person.depends_on = vec!["enum public.mood".to_owned()];
                person.own_depends_on = vec!["enum public.mood".to_owned()];
                person
            }],
            views: vec![
                view("filled", true, &on_person),
                view("outside", false, &[]),
                view("reader", true, &["table public.person", "enum public.mood", "materialized view public.outside"]),
                view("unfilled", unfilled_populated, &on_person),
            ],
            schemas: vec!["public".to_owned()],
            ..DatabaseSchema::default()
        };
        let removed = SchemaDiff::new(with_labels(&["sad", "happy"], false), with_labels(&["happy"], true))
            .generate(&SchemaDiffOptions::default())
            .unwrap();
        assert!(removed.manual.is_empty(), "{:?}", removed.manual);
        let up = removed.up.concat();
        let position = |text: &str| up.find(text).unwrap_or_else(|| panic!("{text} in {up}"));
        for name in ["filled", "reader", "unfilled"] {
            assert!(up.contains(&format!("CREATE MATERIALIZED VIEW public.{name} AS\n")), "{up}");
            assert!(position("ALTER COLUMN mood TYPE") < position(&format!("public.{name} AS")), "{up}");
            assert!(position(&format!("public.{name} AS")) < position("DROP TYPE public.mood__old;"), "{up}");
        }
        assert!(position("DROP TYPE public.mood__old;") < position("REFRESH MATERIALIZED VIEW public.filled;"), "{up}");
        assert!(!up.contains("REFRESH MATERIALIZED VIEW public.unfilled"), "{up}");
        assert!(!up.contains("REFRESH MATERIALIZED VIEW public.reader"), "{up}");
        assert!(
            removed
                .notes
                .iter()
                .any(|note| note.starts_with("materialized view public.reader: recreated WITH NO DATA")),
            "{:?}",
            removed.notes
        );
    }

    #[test]
    fn a_domain_is_held_in_a_container_only_by_a_stored_column() {
        use crate::schema::{CompositeType, Domain};
        let domain = |name: &str, base_type: &str, depends_on: &[&str]| Domain {
            name: QualifiedName::new("public", name),
            base_type: base_type.to_owned(),
            not_null: false,
            default: None,
            collation: None,
            constraints: Vec::new(),
            depends_on: depends_on.iter().map(|need| (*need).to_owned()).collect(),
            own_depends_on: Vec::new(),
            constraints_depend_on: BTreeMap::new(),
            default_depends_on: Vec::new(),
        };
        let base = || {
            let mut schema = schema(vec![]);
            schema.domains = vec![domain("d", "integer", &[]), domain("e", "public.d[]", &["domain public.d"])];
            schema.composite_types = vec![CompositeType {
                name: QualifiedName::new("public", "c"),
                attributes: Vec::new(),
                depends_on: vec!["domain public.d".to_owned()],
            }];
            schema
        };
        let held = |columns: Vec<Vec<Column>>| {
            let mut schema = base();
            schema.tables =
                columns.into_iter().enumerate().map(|(index, columns)| table(&format!("t{index}"), columns)).collect();
            held_in_containers(&schema, "domain public.d")
        };
        // Containers no column uses, and a plain column of the domain.
        assert!(!held(vec![]));
        assert!(!held(vec![vec![column("v", "public.d")]]));
        // Stored containers: an array, a composite, a domain over an array,
        // a table's row type with a column of it.
        assert!(held(vec![vec![column("v", "public.d[]")]]));
        assert!(held(vec![vec![column("v", "public.c")]]));
        assert!(held(vec![vec![column("v", "public.e")]]));
        assert!(held(vec![vec![column("v", "public.d")], vec![column("row", "public.t0")]]));
    }

    #[test]
    fn rebuild_items_come_after_what_they_need_and_otherwise_keep_their_order() {
        let item = |key: &str, needs: &[&str]| RebuildItem {
            key: key.to_owned(),
            needs: needs.iter().map(|need| (*need).to_owned()).collect(),
            drop: String::new(),
            create: String::new(),
        };
        let keys = |items: Vec<RebuildItem>| items.into_iter().map(|item| item.key).collect::<Vec<_>>();
        // A policy reading a view, a check calling a function, a function
        // needing a constraint; needs outside the items do not count.
        let ordered = in_dependency_order(vec![
            item("view v", &["function f", "table t"]),
            item("function f", &["constraint t.k"]),
            item("constraint t.c", &["function f"]),
            item("constraint t.k", &[]),
            item("policy t.p", &["view v"]),
        ]);
        assert_eq!(keys(ordered), ["constraint t.k", "function f", "view v", "constraint t.c", "policy t.p"]);
        // A cycle falls back to the order given.
        assert_eq!(keys(in_dependency_order(vec![item("a", &["b"]), item("b", &["a"])])), ["a", "b"]);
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
    fn a_new_cycle_through_a_partition_key_is_broken_by_a_placeholder_function() {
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
        let placeholder = "CREATE OR REPLACE FUNCTION public.counted_rows()\n RETURNS bigint\n LANGUAGE plpgsql\n \
                           IMMUTABLE\nAS $placeholder$BEGIN RETURN 1; END$placeholder$;";
        let real = "BEGIN ATOMIC\n SELECT count(*) AS count";
        let rendered = desired.render_sql().unwrap().sql;
        let position = |text: &str| rendered.find(text).unwrap_or_else(|| panic!("{text} in {rendered}"));
        assert!(position(placeholder) < position("CREATE TABLE public.counted"), "{rendered}");
        assert!(position("CREATE TABLE public.counted") < position(real), "{rendered}");
        // The function exists when the table is created: the default comes with it.
        assert!(rendered.contains("number bigint DEFAULT public.counted_rows()"), "{rendered}");
        let result = SchemaDiff::new(schema(vec![]), desired).generate(&SchemaDiffOptions::default()).unwrap();
        let (up, down) = (result.up.concat(), result.down.concat());
        let position = |text: &str| up.find(text).unwrap_or_else(|| panic!("{text} in {up}"));
        assert!(position(placeholder) < position("CREATE TABLE public.counted"), "{up}");
        assert!(position("CREATE TABLE public.counted") < position(real), "{up}");
        // Down: the placeholder back (the function no longer reads the
        // table), the table dropped, then the function.
        let drop = |text: &str| down.find(text).unwrap_or_else(|| panic!("{text} in {down}"));
        assert!(drop(placeholder) < drop("DROP TABLE public.counted"), "{down}");
        assert!(drop("DROP TABLE public.counted") < drop("DROP FUNCTION public.counted_rows()"), "{down}");
    }

    #[test]
    fn a_cycle_through_a_function_whose_signature_names_the_table_is_refused() {
        use crate::schema::{Function, RoutineKind};
        let need = || vec!["function public.counted_rows(public.counted)".to_owned()];
        let mut counted = table("counted", vec![column("id", "integer")]);
        counted.partition_key = Some("RANGE (public.counted_rows(counted.*))".to_owned());
        counted.depends_on = need();
        counted.own_depends_on = need();
        let mut desired = schema(vec![counted]);
        desired.functions = vec![Function {
            name: QualifiedName::new("public", "counted_rows"),
            arguments: "item public.counted".to_owned(),
            argument_types: "public.counted".to_owned(),
            kind: RoutineKind::Function,
            definition: "CREATE OR REPLACE FUNCTION public.counted_rows(item public.counted)\n RETURNS bigint\n \
                         LANGUAGE sql\n IMMUTABLE\nBEGIN ATOMIC\n SELECT count(*) AS count\n    FROM \
                         public.counted;\nEND\n"
                .to_owned(),
            depends_on: vec!["table public.counted".to_owned()],
        }];
        let cycle = desired.render_sql().unwrap_err();
        assert_eq!(cycle.objects, ["function public.counted_rows(public.counted)", "table public.counted"]);
        let message =
            SchemaDiff::new(schema(vec![]), desired).generate(&SchemaDiffOptions::default()).unwrap_err().to_string();
        assert!(message.contains("needs table public.counted needs"), "{message}");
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
