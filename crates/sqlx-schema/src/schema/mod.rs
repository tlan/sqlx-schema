//! A typed description of a database's schema, read from the system
//! catalog (no `pg_dump`, which needs a binary matching the server and
//! writes `SET`s, ownership and psql commands no migration may contain).
//!
//! A [`DatabaseSchema`] can be
//!
//! * read from a database ([`DatabaseSchema::capture`], PostgreSQL 13+);
//! * compared with another ([`DatabaseSchema::compare`]): every object
//!   becomes a key (`column public.person.email`, names quoted where SQL
//!   needs it, so different objects never share a key) and a definition;
//! * rendered as SQL ([`DatabaseSchema::render_sql`]): `CREATE` statements
//!   in dependency order, which build the same schema on an empty database
//!   (a function whose `BEGIN ATOMIC` body reads a table that cannot be
//!   created without it, called by a partition key or generated column, is
//!   created first as a placeholder and replaced; refused,
//!   [`DependencyCycle`], only when its own signature needs that table);
//! * written to and read from a file ([`SchemaFormat`]: JSON or YAML, with
//!   a stable order, so a diff of the file is reviewable);
//! * diffed into the changes that turn one schema into another
//!   ([`SchemaDiff`]).
//!
//! What it covers: schemas (also empty ones), extensions, enums, domains
//! and their constraints, composite types, sequences, functions and
//! procedures, tables (columns with type, not null, default, identity,
//! generated expression and collation; constraints; indexes; triggers and
//! when they fire; replica identity; row-level security and policies; partitioning; storage options, toast
//! ones too; unlogged), views and materialized views (with their indexes,
//! triggers and replica identity). Objects that belong to an extension are left to the
//! extension. The framework's own state tables are never part of it.
//!
//! What it does not cover: privileges and ownership, comments, roles and
//! other cluster-wide objects, column storage and statistics settings,
//! sequence values and data (whether a materialized view holds rows is
//! captured and rendered, but not compared), and the names PostgreSQL 18 gives NOT NULL
//! constraints. Objects it sees but cannot describe (rules, statistics
//! objects, event triggers, aggregates and window functions, operators,
//! operator classes and families, collations, conversions, range and base
//! types, text search objects, casts, foreign data wrappers, foreign
//! tables and servers, publications, table inheritance, typed tables,
//! table access methods other than heap, unlogged sequences of their own,
//! a partition's own column default or NOT NULL, a partition's copy of its
//! parent's trigger firing otherwise, a replica identity whose index was
//! dropped, NOT NULL constraints that
//! are NOT VALID or NO INHERIT, invalid indexes and pending partition
//! detaches, which interrupted concurrent statements leave) are listed in
//! [`DatabaseSchema::unsupported`]: they are compared by name, and SQL is
//! never rendered for them; commands that would need to render one refuse
//! or leave it to a person. Nothing is guessed.

mod capture;
mod compare;
mod diff;
mod file;
pub(crate) mod quote;
mod render;

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

pub use compare::{SchemaComparison, SchemaDifference};
pub use diff::{
    ManualChange, RenameAnswer, RenameCandidate, RenameKind, RenameQuestion, SchemaDiff, SchemaDiffOptions,
    SchemaDiffResult,
};
pub use file::{SchemaFileError, SchemaFormat};
pub use render::{DependencyCycle, RenderedSchema};

/// The current version of the file format ([`DatabaseSchema::format`]).
pub const SCHEMA_FILE_FORMAT_VERSION: u32 = 1;

/// A name inside a schema (namespace), e.g. a table `public.person`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualifiedName {
    /// The schema (namespace), e.g. `public`.
    pub schema: String,
    /// The name within the schema.
    pub name: String,
}

impl QualifiedName {
    /// A name in `schema`.
    pub fn new(schema: impl Into<String>, name: impl Into<String>) -> Self {
        QualifiedName { schema: schema.into(), name: name.into() }
    }

    /// `"schema"."name"`, every part quoted, for use in SQL.
    pub fn quoted(&self) -> String {
        format!("{}.{}", quote::always(&self.schema), quote::always(&self.name))
    }

    /// `schema.name`, each part quoted only when SQL needs it, as rendered
    /// SQL shows it.
    pub fn sql(&self) -> String {
        format!("{}.{}", quote::identifier(&self.schema), quote::identifier(&self.name))
    }
}

/// As [`QualifiedName::sql`]: quoted where SQL needs it, so two different
/// names never print the same (`public."a.b"` is not `public.a.b`).
impl fmt::Display for QualifiedName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.sql())
    }
}

/// The schema of one database, without the framework's state tables.
///
/// Every list is in a stable order (by name; columns in table order), so
/// two captures of the same schema serialise to the same text.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct DatabaseSchema {
    /// The file format's version ([`SCHEMA_FILE_FORMAT_VERSION`]).
    #[serde(default = "current_format")]
    pub format: u32,
    /// The major version of the server it was read from, e.g. `18`.
    /// Definitions are PostgreSQL's own text, which can differ between
    /// major versions; comparisons across versions may show such
    /// differences.
    #[serde(default)]
    pub server_major_version: u32,
    /// The schemas (namespaces) it is limited to ([`DatabaseSchema::restricted_to`]);
    /// empty: every user schema.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope: Vec<String>,
    /// The user schemas (namespaces), also empty ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schemas: Vec<String>,
    /// Installed extensions (their objects are not listed elsewhere).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<Extension>,
    /// Enum types.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enums: Vec<EnumType>,
    /// Domains.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<Domain>,
    /// Composite types made with `CREATE TYPE ... AS (...)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub composite_types: Vec<CompositeType>,
    /// Sequences, except the ones identity columns own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sequences: Vec<Sequence>,
    /// Functions and procedures.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub functions: Vec<Function>,
    /// Tables, partitioned tables and partitions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<Table>,
    /// Views and materialized views.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub views: Vec<View>,
    /// Objects the model sees but cannot describe; compared by name only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported: Vec<UnsupportedObject>,
}

fn current_format() -> u32 {
    SCHEMA_FILE_FORMAT_VERSION
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_true(value: &bool) -> bool {
    *value
}

fn true_by_default() -> bool {
    true
}

/// An installed extension.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Extension {
    /// Its name, e.g. `pgcrypto`.
    pub name: String,
    /// The schema its objects are in.
    pub schema: String,
    /// Extensions it needs (created first).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
}

/// An enum type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct EnumType {
    /// Its name.
    pub name: QualifiedName,
    /// Its labels in sort order.
    pub labels: Vec<String>,
}

/// A named constraint and its definition as PostgreSQL prints it
/// (`pg_get_constraintdef`), e.g. `CHECK (VALUE > 0)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct DomainConstraint {
    /// The constraint's name.
    pub name: String,
    /// Its definition.
    pub definition: String,
}

/// A domain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Domain {
    /// Its name.
    pub name: QualifiedName,
    /// The type it is based on, as SQL (`integer`, `public.other_domain`).
    pub base_type: String,
    /// `NOT NULL`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub not_null: bool,
    /// The default expression.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// A collation other than the base type's, as SQL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collation: Option<String>,
    /// Its `CHECK` constraints.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<DomainConstraint>,
    /// Objects it needs (keys as [`DatabaseSchema::compare`] names them).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// What each of its constraints needs, by constraint name (part of
    /// `depends_on`): a constraint closing a dependency cycle (calling a
    /// function whose `BEGIN ATOMIC` body reads a table of this domain) is
    /// added after the domain is created.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub constraints_depend_on: BTreeMap<String, Vec<String>>,
    /// What its default needs (part of `depends_on`; not its base type,
    /// which the domain itself needs): a default closing a dependency
    /// cycle (calling a function whose `BEGIN ATOMIC` body reads a table of
    /// this domain) is set after the domain is created.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_depends_on: Vec<String>,
    /// What it needs itself, its base type (part of `depends_on`): what
    /// it still needs without the default and constraints added later.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub own_depends_on: Vec<String>,
}

/// One attribute of a composite type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct CompositeAttribute {
    /// The attribute's name.
    pub name: String,
    /// Its type, as SQL.
    pub data_type: String,
    /// A collation other than the type's, as SQL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collation: Option<String>,
}

/// A composite type made with `CREATE TYPE ... AS (...)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct CompositeType {
    /// Its name.
    pub name: QualifiedName,
    /// Its attributes in order.
    pub attributes: Vec<CompositeAttribute>,
    /// Objects it needs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

/// The options of a sequence (or an identity column's sequence).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct SequenceOptions {
    /// `START WITH`.
    pub start: i64,
    /// `INCREMENT BY`.
    pub increment: i64,
    /// `MINVALUE`.
    pub min_value: i64,
    /// `MAXVALUE`.
    pub max_value: i64,
    /// `CACHE`.
    pub cache: i64,
    /// `CYCLE`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cycle: bool,
}

impl SequenceOptions {
    /// The options PostgreSQL chooses when none are given, for a sequence
    /// of `data_type` (`smallint`, `integer` or `bigint`) counting in the
    /// direction of `increment`.
    pub fn defaults(data_type: &str, increment: i64) -> Self {
        let (type_min, type_max) = match data_type {
            "smallint" => (i64::from(i16::MIN), i64::from(i16::MAX)),
            "integer" => (i64::from(i32::MIN), i64::from(i32::MAX)),
            _ => (i64::MIN, i64::MAX),
        };
        let (min_value, max_value) = if increment > 0 { (1, type_max) } else { (type_min, -1) };
        let start = if increment > 0 { min_value } else { max_value };
        SequenceOptions { start, increment, min_value, max_value, cache: 1, cycle: false }
    }
}

/// The column a sequence belongs to (`OWNED BY`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct ColumnReference {
    /// The table.
    pub table: QualifiedName,
    /// The column.
    pub column: String,
}

/// A sequence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Sequence {
    /// Its name.
    pub name: QualifiedName,
    /// `smallint`, `integer` or `bigint`.
    pub data_type: String,
    /// Its options.
    pub options: SequenceOptions,
    /// The column it belongs to, e.g. a `serial` column's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<ColumnReference>,
}

/// Function or procedure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum RoutineKind {
    /// `CREATE FUNCTION`.
    Function,
    /// `CREATE PROCEDURE`.
    Procedure,
}

/// A function or procedure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Function {
    /// Its name.
    pub name: QualifiedName,
    /// Its identity arguments, e.g. `name text, age integer`.
    pub arguments: String,
    /// The types of its identity arguments, e.g. `text, integer`: what
    /// PostgreSQL tells functions of one name apart by (parameter names
    /// are not part of it, and `CREATE OR REPLACE` cannot change them).
    pub argument_types: String,
    /// Function or procedure.
    pub kind: RoutineKind,
    /// The whole `CREATE OR REPLACE ...` statement (`pg_get_functiondef`).
    pub definition: String,
    /// Objects it needs (keys as [`DatabaseSchema::compare`] names them; a
    /// `BEGIN ATOMIC` body may need a table constraint, `constraint
    /// schema.table.name`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

impl Function {
    /// `schema.name(argument types)`, how the comparison names it.
    pub fn signature(&self) -> String {
        format!("{}({})", self.name, self.argument_types)
    }
}

/// An identity column's kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityKind {
    /// `GENERATED ALWAYS AS IDENTITY`.
    Always,
    /// `GENERATED BY DEFAULT AS IDENTITY`.
    ByDefault,
}

/// An identity column's settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Identity {
    /// Always or by default.
    pub kind: IdentityKind,
    /// Its sequence's options.
    pub options: SequenceOptions,
}

/// A generated column's kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum GeneratedKind {
    /// Computed when written and stored.
    Stored,
    /// Computed when read (PostgreSQL 18+).
    Virtual,
}

/// A generated column's expression.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Generated {
    /// The expression.
    pub expression: String,
    /// Stored or virtual.
    pub kind: GeneratedKind,
}

/// A column of a table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Column {
    /// Its name.
    pub name: String,
    /// Its type, as SQL (`text`, `character varying(80)`, `public.mood`).
    pub data_type: String,
    /// `NOT NULL`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub not_null: bool,
    /// The default expression.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// Identity settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
    /// Generated expression.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated: Option<Generated>,
    /// A collation other than the type's, as SQL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collation: Option<String>,
}

/// What kind of constraint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ConstraintKind {
    /// `PRIMARY KEY`.
    PrimaryKey,
    /// `UNIQUE`.
    Unique,
    /// `CHECK`.
    Check,
    /// `EXCLUDE`.
    Exclusion,
    /// `FOREIGN KEY`.
    ForeignKey,
}

/// A table constraint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Constraint {
    /// Its name.
    pub name: String,
    /// Its kind.
    pub kind: ConstraintKind,
    /// Its definition (`pg_get_constraintdef`), e.g. `PRIMARY KEY (rid)`.
    pub definition: String,
}

/// An index, or a trigger: a name and the statement that creates it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct NamedStatement {
    /// Its name.
    pub name: String,
    /// The `CREATE INDEX` or `CREATE TRIGGER` statement as PostgreSQL
    /// prints it.
    pub definition: String,
    /// When a trigger fires, if not as created (`None`: in the origin and
    /// local session replication roles). Always `None` for an index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firing: Option<TriggerFiring>,
}

/// When a trigger fires other than as created (`ALTER TABLE ... DISABLE
/// TRIGGER` and its kin).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerFiring {
    /// Never (`DISABLE TRIGGER`).
    Disabled,
    /// Only when `session_replication_role` is `replica` (`ENABLE REPLICA TRIGGER`).
    Replica,
    /// Whatever the session replication role (`ENABLE ALWAYS TRIGGER`).
    Always,
}

impl TriggerFiring {
    /// The `ALTER TABLE` clause that sets it, e.g. `ENABLE REPLICA`.
    pub fn clause(self) -> &'static str {
        match self {
            TriggerFiring::Disabled => "DISABLE",
            TriggerFiring::Replica => "ENABLE REPLICA",
            TriggerFiring::Always => "ENABLE ALWAYS",
        }
    }
}

/// Row-level security of a table: enabled, forced, or both (forcing is
/// kept while it is disabled, and applies once it is enabled).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct RowSecurity {
    /// Enabled (`ENABLE ROW LEVEL SECURITY`); files written before this
    /// field existed listed only enabled tables.
    #[serde(default = "true_by_default", skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// Also for the table's owner (`FORCE ROW LEVEL SECURITY`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub forced: bool,
}

/// A table's (or materialized view's) replica identity other than the default (its primary key):
/// what `UPDATE` and `DELETE` write to the WAL to identify the old row for
/// logical replication.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplicaIdentity {
    /// The whole row (`REPLICA IDENTITY FULL`).
    Full,
    /// Nothing (`REPLICA IDENTITY NOTHING`).
    Nothing,
    /// The columns of a unique index of the table (`REPLICA IDENTITY USING
    /// INDEX`).
    Index {
        /// The index's name (in the table's schema).
        name: String,
    },
}

impl ReplicaIdentity {
    /// The clause after `REPLICA IDENTITY`, e.g. `USING INDEX person_email`.
    pub fn clause(&self) -> String {
        match self {
            ReplicaIdentity::Full => "FULL".to_owned(),
            ReplicaIdentity::Nothing => "NOTHING".to_owned(),
            ReplicaIdentity::Index { name } => format!("USING INDEX {}", quote::identifier(name)),
        }
    }
}

/// A row-level security policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// Its name.
    pub name: String,
    /// Permissive (`true`) or restrictive.
    pub permissive: bool,
    /// `ALL`, `SELECT`, `INSERT`, `UPDATE` or `DELETE`.
    pub command: String,
    /// The roles it applies to (`public` for everyone).
    pub roles: Vec<String>,
    /// The `USING` expression.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub using: Option<String>,
    /// The `WITH CHECK` expression.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_check: Option<String>,
}

/// A partition's parent and bound.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Partition {
    /// The partitioned table.
    pub parent: QualifiedName,
    /// The bound, e.g. `FOR VALUES FROM ('2026-01-01') TO ('2027-01-01')`.
    pub bound: String,
}

/// A table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Table {
    /// Its name.
    pub name: QualifiedName,
    /// `UNLOGGED`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unlogged: bool,
    /// For a partitioned table, its key, e.g. `RANGE (created)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition_key: Option<String>,
    /// For a partition, its parent and bound (its columns come from the
    /// parent and are not listed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition_of: Option<Partition>,
    /// Its columns in table order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<Column>,
    /// Its constraints (not the `NOT NULL` ones, which are on the columns),
    /// not counting the ones a partition inherits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<Constraint>,
    /// Its indexes, except those of constraints and those a partition
    /// inherits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indexes: Vec<NamedStatement>,
    /// Its triggers, except those a partition inherits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<NamedStatement>,
    /// Its replica identity, when not the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica_identity: Option<ReplicaIdentity>,
    /// Row-level security, when enabled or forced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_security: Option<RowSecurity>,
    /// Its policies.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policies: Vec<Policy>,
    /// Storage options, e.g. `fillfactor=70`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// Objects it needs (also its column defaults, generated columns,
    /// checks and exclusion constraints, which are created with it).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// What each column's default or generated expression needs, by column
    /// name (part of `depends_on`): a default closing a dependency cycle
    /// (calling a function whose `BEGIN ATOMIC` body reads this table) is
    /// set after the table is created, as `pg_dump` does.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub defaults_depend_on: BTreeMap<String, Vec<String>>,
    /// What each check and exclusion constraint needs, by constraint name
    /// (part of `depends_on`); one closing a dependency cycle is added after
    /// the table is created.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub constraints_depend_on: BTreeMap<String, Vec<String>>,
    /// What it needs itself, not through a column default, generated
    /// expression or constraint (part of `depends_on`): its column types,
    /// its partition key, the table it is a partition of. What it still
    /// needs without the parts added later.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub own_depends_on: Vec<String>,
    /// Objects its indexes, triggers and policies need: these are created
    /// after every table and view, so they do not order its creation, but
    /// what they use cannot change under them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts_depend_on: Vec<String>,
}

impl Table {
    /// The column named `name`.
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|column| column.name == name)
    }
}

/// A view or materialized view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct View {
    /// Its name.
    pub name: QualifiedName,
    /// A materialized view.
    #[serde(default, skip_serializing_if = "is_false")]
    pub materialized: bool,
    /// The query (`pg_get_viewdef`).
    pub definition: String,
    /// Whether a materialized view holds its query's rows (`false`: made or
    /// refreshed `WITH NO DATA`, and cannot be read until refreshed).
    /// Always `true` for a view. This is data, not schema (an application
    /// refreshes it): rendering reproduces it, but it is not compared and
    /// diffs leave it alone.
    #[serde(default = "true_by_default", skip_serializing_if = "is_true")]
    pub populated: bool,
    /// Options, e.g. `security_barrier=true` (a materialized view's
    /// storage options, `toast.` ones too).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// The indexes of a materialized view.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indexes: Vec<NamedStatement>,
    /// A materialized view's replica identity, when not the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica_identity: Option<ReplicaIdentity>,
    /// Its triggers (`INSTEAD OF`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<NamedStatement>,
    /// Objects it needs (keys as [`DatabaseSchema::compare`] names them; a
    /// view grouping by a primary key needs it, `constraint
    /// schema.table.name`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// Objects its indexes and triggers need (created after every table
    /// and view).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts_depend_on: Vec<String>,
}

/// An object the model sees but cannot describe.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct UnsupportedObject {
    /// What it is, e.g. `rule`, `statistics`, `foreign table`.
    pub kind: String,
    /// The schema it is in; `None` for database-wide objects (casts,
    /// event triggers, publications).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Its name, e.g. `public.person.protect`.
    pub name: String,
}

impl fmt::Display for UnsupportedObject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} {}", self.kind, self.name)
    }
}

impl DatabaseSchema {
    /// The table named `name`.
    pub fn table(&self, name: &QualifiedName) -> Option<&Table> {
        self.tables.iter().find(|table| &table.name == name)
    }

    /// Tables that hold rows (not partitioned parents, whose rows are in
    /// their partitions), for data comparison.
    pub fn data_tables(&self) -> Vec<QualifiedName> {
        self.tables.iter().filter(|table| table.partition_key.is_none()).map(|table| table.name.clone()).collect()
    }

    /// Only the objects in `schemas` (extensions too, by the schema their
    /// objects are in): for comparing part of a database.
    pub fn restricted_to(&self, schemas: &[String]) -> DatabaseSchema {
        let keep = |name: &QualifiedName| schemas.contains(&name.schema);
        DatabaseSchema {
            format: self.format,
            server_major_version: self.server_major_version,
            scope: schemas.to_vec(),
            schemas: self.schemas.iter().filter(|schema| schemas.contains(schema)).cloned().collect(),
            extensions: self.extensions.iter().filter(|item| schemas.contains(&item.schema)).cloned().collect(),
            enums: self.enums.iter().filter(|item| keep(&item.name)).cloned().collect(),
            domains: self.domains.iter().filter(|item| keep(&item.name)).cloned().collect(),
            composite_types: self.composite_types.iter().filter(|item| keep(&item.name)).cloned().collect(),
            sequences: self.sequences.iter().filter(|item| keep(&item.name)).cloned().collect(),
            functions: self.functions.iter().filter(|item| keep(&item.name)).cloned().collect(),
            tables: self.tables.iter().filter(|item| keep(&item.name)).cloned().collect(),
            views: self.views.iter().filter(|item| keep(&item.name)).cloned().collect(),
            unsupported: self
                .unsupported
                .iter()
                // Database-wide objects (event triggers, casts) have no schema.
                .filter(|item| item.schema.as_ref().is_none_or(|schema| schemas.contains(schema)))
                .cloned()
                .collect(),
        }
    }

    /// Without the objects `base` has too (by name): what an empty
    /// database already has, such as objects a scratch setup creates or a
    /// template provides, which SQL building this schema must not create
    /// again.
    pub fn without(&self, base: &DatabaseSchema) -> DatabaseSchema {
        let keys = base.objects();
        let absent = |key: String| !keys.contains_key(&key);
        DatabaseSchema {
            format: self.format,
            server_major_version: self.server_major_version,
            scope: self.scope.clone(),
            schemas: self
                .schemas
                .iter()
                .filter(|schema| absent(format!("schema {}", quote::identifier(schema))))
                .cloned()
                .collect(),
            extensions: self
                .extensions
                .iter()
                .filter(|item| absent(format!("extension {}", quote::identifier(&item.name))))
                .cloned()
                .collect(),
            enums: self.enums.iter().filter(|item| absent(format!("enum {}", item.name))).cloned().collect(),
            domains: self.domains.iter().filter(|item| absent(format!("domain {}", item.name))).cloned().collect(),
            composite_types: self
                .composite_types
                .iter()
                .filter(|item| absent(format!("type {}", item.name)))
                .cloned()
                .collect(),
            sequences: self
                .sequences
                .iter()
                .filter(|item| absent(format!("sequence {}", item.name)))
                .cloned()
                .collect(),
            functions: self
                .functions
                .iter()
                .filter(|item| absent(format!("function {}", item.signature())))
                .cloned()
                .collect(),
            tables: self.tables.iter().filter(|item| absent(format!("table {}", item.name))).cloned().collect(),
            views: self
                .views
                .iter()
                .filter(|item| {
                    let kind = if item.materialized { "materialized view" } else { "view" };
                    absent(format!("{kind} {}", item.name))
                })
                .cloned()
                .collect(),
            unsupported: self.unsupported.iter().filter(|item| !base.unsupported.contains(item)).cloned().collect(),
        }
    }

    /// Whether it has no objects at all (an empty `public` schema counts
    /// as nothing).
    pub fn is_empty(&self) -> bool {
        self.schemas.iter().all(|schema| schema == "public")
            && self.extensions.iter().all(|extension| extension.name == "plpgsql")
            && self.enums.is_empty()
            && self.domains.is_empty()
            && self.composite_types.is_empty()
            && self.sequences.is_empty()
            && self.functions.is_empty()
            && self.tables.is_empty()
            && self.views.is_empty()
            && self.unsupported.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricting_keeps_the_objects_and_extensions_of_the_named_schemas_only() {
        let schema = DatabaseSchema {
            schemas: vec!["app".to_owned(), "public".to_owned()],
            extensions: vec![
                Extension { name: "pgcrypto".to_owned(), schema: "app".to_owned(), requires: vec![] },
                Extension { name: "pg_stat_statements".to_owned(), schema: "public".to_owned(), requires: vec![] },
            ],
            enums: vec![
                EnumType { name: QualifiedName::new("app", "mood"), labels: vec![] },
                EnumType { name: QualifiedName::new("public", "other"), labels: vec![] },
            ],
            unsupported: vec![
                UnsupportedObject { kind: "event trigger".to_owned(), schema: None, name: "audit".to_owned() },
                UnsupportedObject { kind: "cast".to_owned(), schema: None, name: "(public.a AS public.b)".to_owned() },
                UnsupportedObject {
                    kind: "rule".to_owned(),
                    schema: Some("public".to_owned()),
                    name: "public.t.r".to_owned(),
                },
            ],
            ..DatabaseSchema::default()
        };
        let restricted = schema.restricted_to(&["app".to_owned()]);
        assert_eq!(restricted.scope, ["app"]);
        assert_eq!(restricted.schemas, ["app"]);
        assert_eq!(restricted.extensions.len(), 1);
        assert_eq!(restricted.extensions[0].name, "pgcrypto");
        assert_eq!(restricted.enums.len(), 1);
        assert_eq!(restricted.unsupported.len(), 2, "database-wide objects stay");
    }

    #[test]
    fn enums_with_a_comma_in_a_label_differ_from_ones_with_two_labels() {
        let with_labels = |labels: &[&str]| DatabaseSchema {
            enums: vec![EnumType {
                name: QualifiedName::new("public", "mood"),
                labels: labels.iter().map(|label| (*label).to_owned()).collect(),
            }],
            ..DatabaseSchema::default()
        };
        assert!(!with_labels(&["a,b"]).compare(&with_labels(&["a", "b"])).is_identical());
        assert!(with_labels(&["a", "b"]).compare(&with_labels(&["a", "b"])).is_identical());
    }

    #[test]
    fn composite_attribute_names_are_quoted_in_the_comparison() {
        let attribute = |name: &str, data_type: &str| CompositeAttribute {
            name: name.to_owned(),
            data_type: data_type.to_owned(),
            collation: None,
        };
        let with_attributes = |attributes: Vec<CompositeAttribute>| DatabaseSchema {
            composite_types: vec![CompositeType {
                name: QualifiedName::new("public", "pair"),
                attributes,
                depends_on: vec![],
            }],
            ..DatabaseSchema::default()
        };
        let one = with_attributes(vec![attribute("a integer, b", "integer")]);
        let two = with_attributes(vec![attribute("a", "integer"), attribute("b", "integer")]);
        assert!(!one.compare(&two).is_identical());
    }

    #[test]
    fn policy_roles_are_quoted_in_the_comparison() {
        let with_roles = |roles: &[&str]| DatabaseSchema {
            tables: vec![Table {
                name: QualifiedName::new("public", "t"),
                unlogged: false,
                partition_key: None,
                partition_of: None,
                columns: vec![],
                constraints: vec![],
                indexes: vec![],
                triggers: vec![],
                replica_identity: None,
                row_security: None,
                policies: vec![Policy {
                    name: "p".to_owned(),
                    permissive: true,
                    command: "ALL".to_owned(),
                    roles: roles.iter().map(|role| (*role).to_owned()).collect(),
                    using: None,
                    with_check: None,
                }],
                options: vec![],
                depends_on: vec![],
                defaults_depend_on: BTreeMap::new(),
                constraints_depend_on: BTreeMap::new(),
                own_depends_on: Vec::new(),
                parts_depend_on: vec![],
            }],
            ..DatabaseSchema::default()
        };
        assert!(!with_roles(&["a,b"]).compare(&with_roles(&["a", "b"])).is_identical());
        assert!(with_roles(&["a", "b"]).compare(&with_roles(&["a", "b"])).is_identical());
    }
}
