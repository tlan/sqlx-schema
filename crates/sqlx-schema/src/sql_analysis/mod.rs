//! Static analysis of migration SQL: which database objects a migration
//! defines and which it uses, and the dependencies between migrations that
//! follow from that.
//!
//! The SQL is parsed with PostgreSQL's own parser (`libpg_query`, through
//! the `pg_query` crate), so every statement PostgreSQL accepts is read
//! exactly; no database is needed. The module knows nothing about the
//! catalog: it works on file names, SQL text and migration ids.
//!
//! The parser is behind the `sql-analysis` feature (on by default), because
//! building it needs libclang. Without the feature the types and
//! [`infer_dependencies_from`] remain, but [`analyse_migration`] reports every
//! file as unanalysed (see [`ANALYSIS_AVAILABLE`]).
//!
//! The analysis is conservative. It never guesses: a statement it cannot
//! parse or does not understand (a `DO` block, a function body, `SET
//! search_path`, an unknown statement type) is reported in
//! [`MigrationAnalysis::unanalysed`] with its file and line, and the
//! migration's dependencies are then incomplete. Where it is unsure which
//! object a reference means, it records every candidate, because a false
//! dependency is cheap and a missed one is not.
//!
//! Identifiers are compared the way PostgreSQL compares them: the parser
//! folds unquoted identifiers to lower case and keeps quoted ones. An
//! unqualified name matches the same name in any schema, since the search
//! path is not known statically.

// Without the `sql-analysis` feature nothing parses SQL, so the model of what
// the parser finds is mostly unused.
#![cfg_attr(not(feature = "sql-analysis"), allow(dead_code))]

mod dependencies;
#[cfg(feature = "sql-analysis")]
mod references;
#[cfg(feature = "sql-analysis")]
mod statement;

use std::collections::BTreeSet;
use std::fmt;

#[cfg(all(test, feature = "sql-analysis"))]
pub use dependencies::infer_dependencies;
pub use dependencies::infer_dependencies_from;

/// The name recorded for an object PostgreSQL names itself (an index or
/// constraint created without a name, the sequence of a `serial` column).
/// The real name is not predicted; `*` matches any name instead, so a later
/// reference to the generated name still finds the migration that made it.
pub const UNNAMED: &str = "*";

/// A possibly schema-qualified object name, e.g. `public.person` or `person`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QualifiedName {
    /// The schema, when the SQL names one.
    pub schema: Option<String>,
    /// The object's name within its schema.
    pub name: String,
}

impl QualifiedName {
    /// An unqualified name.
    pub fn unqualified(name: impl Into<String>) -> Self {
        QualifiedName { schema: None, name: name.into() }
    }

    /// A name qualified with `schema`.
    pub fn qualified(schema: impl Into<String>, name: impl Into<String>) -> Self {
        QualifiedName { schema: Some(schema.into()), name: name.into() }
    }

    /// Whether both may name the same object: equal names (or one is
    /// [`UNNAMED`]), and equal schemas unless one of them is unqualified.
    pub fn may_be_same_as(&self, other: &QualifiedName) -> bool {
        (self.name == other.name || self.name == UNNAMED || other.name == UNNAMED)
            && match (&self.schema, &other.schema) {
                (Some(schema), Some(other_schema)) => schema == other_schema,
                _ => true,
            }
    }
}

impl fmt::Display for QualifiedName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.schema {
            Some(schema) => write!(formatter, "{schema}.{}", self.name),
            None => formatter.write_str(&self.name),
        }
    }
}

/// A database object a migration defines or uses.
///
/// Tables, views, indexes and sequences share one namespace in PostgreSQL
/// (they are all relations), and a reference such as `FROM x` does not say
/// which kind `x` is. References are therefore recorded as [`SqlObject::Table`],
/// and the four relation kinds are treated as the same object when their
/// names match.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum SqlObject {
    /// A schema.
    Schema(String),
    /// An extension.
    Extension(String),
    /// A table, or any relation referenced by name.
    Table(QualifiedName),
    /// A view or materialized view.
    View(QualifiedName),
    /// An index.
    Index(QualifiedName),
    /// A sequence.
    Sequence(QualifiedName),
    /// A column of a relation.
    Column {
        /// The relation.
        table: QualifiedName,
        /// The column name.
        column: String,
    },
    /// Every column of a relation, used by e.g. `SELECT *`, `INSERT` without
    /// a column list, or a foreign key to the referenced table's primary key.
    AllColumns(QualifiedName),
    /// A named table constraint.
    Constraint {
        /// The table.
        table: QualifiedName,
        /// The constraint name.
        name: String,
    },
    /// A type or domain.
    Type(QualifiedName),
    /// A function or procedure.
    Function(QualifiedName),
    /// An operator, e.g. `%` or `@>`.
    Operator(QualifiedName),
    /// An operator class, e.g. `gin_trgm_ops`.
    OperatorClass(QualifiedName),
    /// `child` inherits the columns of `parent` (`INHERITS`, a partition):
    /// columns added to the parent later appear in the child too.
    Inherits {
        /// The inheriting table or partition.
        child: QualifiedName,
        /// The parent table.
        parent: QualifiedName,
    },
}

impl SqlObject {
    /// The relation's name when this is a table, view, index or sequence.
    pub fn relation_name(&self) -> Option<&QualifiedName> {
        match self {
            SqlObject::Table(name) | SqlObject::View(name) | SqlObject::Index(name) | SqlObject::Sequence(name) => {
                Some(name)
            }
            _ => None,
        }
    }

    /// The name when this is a table or view: the relations that have
    /// columns and constraints.
    pub fn table_name(&self) -> Option<&QualifiedName> {
        match self {
            SqlObject::Table(name) | SqlObject::View(name) => Some(name),
            _ => None,
        }
    }

    /// The relation a column, all-columns reference or constraint belongs to.
    pub fn owning_table(&self) -> Option<&QualifiedName> {
        match self {
            SqlObject::Column { table, .. } | SqlObject::AllColumns(table) | SqlObject::Constraint { table, .. } => {
                Some(table)
            }
            _ => None,
        }
    }

    /// Whether PostgreSQL chose the object's name ([`UNNAMED`]).
    pub fn is_unnamed(&self) -> bool {
        match self {
            SqlObject::Index(name) | SqlObject::Sequence(name) => name.name == UNNAMED,
            SqlObject::Constraint { name, .. } => name == UNNAMED,
            _ => false,
        }
    }

    /// The schema the object's name is qualified with, if any.
    pub fn schema(&self) -> Option<&str> {
        match self {
            SqlObject::Schema(_) | SqlObject::Extension(_) => None,
            SqlObject::Table(name)
            | SqlObject::View(name)
            | SqlObject::Index(name)
            | SqlObject::Sequence(name)
            | SqlObject::AllColumns(name)
            | SqlObject::Type(name)
            | SqlObject::Function(name)
            | SqlObject::Operator(name)
            | SqlObject::OperatorClass(name)
            | SqlObject::Column { table: name, .. }
            | SqlObject::Constraint { table: name, .. }
            | SqlObject::Inherits { child: name, .. } => name.schema.as_deref(),
        }
    }

    /// Whether both may denote the same object (see [`QualifiedName::may_be_same_as`]).
    /// A unique, primary key or exclusion constraint and the index backing it
    /// share their name, so an index and a constraint of the same name may be
    /// the same object too.
    pub fn may_be_same_as(&self, other: &SqlObject) -> bool {
        if let (Some(name), Some(other_name)) = (self.relation_name(), other.relation_name()) {
            // A name PostgreSQL chose stands for an object of that kind only.
            let unnamed = self.is_unnamed() || other.is_unnamed();
            return name.may_be_same_as(other_name)
                && (!unnamed || std::mem::discriminant(self) == std::mem::discriminant(other));
        }
        match (self, other) {
            (SqlObject::Index(index), SqlObject::Constraint { table, name })
            | (SqlObject::Constraint { table, name }, SqlObject::Index(index)) => {
                let constraint_index = QualifiedName { schema: table.schema.clone(), name: name.clone() };
                return index.may_be_same_as(&constraint_index);
            }
            (
                SqlObject::Inherits { child, parent },
                SqlObject::Inherits { child: other_child, parent: other_parent },
            ) => return child.may_be_same_as(other_child) && parent.may_be_same_as(other_parent),
            _ => {}
        }
        match (self, other) {
            (SqlObject::Schema(name), SqlObject::Schema(other_name))
            | (SqlObject::Extension(name), SqlObject::Extension(other_name)) => name == other_name,
            (SqlObject::Type(name), SqlObject::Type(other_name))
            | (SqlObject::Function(name), SqlObject::Function(other_name))
            | (SqlObject::Operator(name), SqlObject::Operator(other_name))
            | (SqlObject::OperatorClass(name), SqlObject::OperatorClass(other_name))
            | (SqlObject::AllColumns(name), SqlObject::AllColumns(other_name)) => name.may_be_same_as(other_name),
            (SqlObject::Column { table, column }, SqlObject::Column { table: other_table, column: other_column }) => {
                column == other_column && table.may_be_same_as(other_table)
            }
            (SqlObject::Constraint { table, name }, SqlObject::Constraint { table: other_table, name: other_name }) => {
                name == other_name && table.may_be_same_as(other_table)
            }
            _ => false,
        }
    }
}

impl fmt::Display for SqlObject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SqlObject::Schema(name) => write!(formatter, "schema {name}"),
            SqlObject::Extension(name) => write!(formatter, "extension {name}"),
            SqlObject::Table(name) => write!(formatter, "table {name}"),
            SqlObject::View(name) => write!(formatter, "view {name}"),
            SqlObject::Index(name) => write!(formatter, "index {name}"),
            SqlObject::Sequence(name) => write!(formatter, "sequence {name}"),
            SqlObject::Column { table, column } => write!(formatter, "column {table}.{column}"),
            SqlObject::AllColumns(table) => write!(formatter, "all columns of {table}"),
            SqlObject::Constraint { table, name } => write!(formatter, "constraint {name} on {table}"),
            SqlObject::Type(name) => write!(formatter, "type {name}"),
            SqlObject::Function(name) => write!(formatter, "function {name}"),
            SqlObject::Operator(name) => write!(formatter, "operator {name}"),
            SqlObject::OperatorClass(name) => write!(formatter, "operator class {name}"),
            SqlObject::Inherits { child, parent } => write!(formatter, "{child} inheriting from {parent}"),
        }
    }
}

/// How a migration changes an object it defines.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Change {
    /// Creates it (also the new name of a rename).
    Create,
    /// Changes it in place, e.g. `ALTER TABLE ... ADD COLUMN` alters the table.
    Alter,
    /// Renames it away (the new name is a [`Change::Create`]).
    Rename,
    /// Drops it.
    Drop,
}

/// An object a migration defines, and how.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Definition {
    /// The object.
    pub object: SqlObject,
    /// What the migration does to it.
    pub change: Change,
}

/// A statement the analysis could not account for.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnanalysedStatement {
    /// The SQL file, e.g. `up.pre.sql`.
    pub file_name: String,
    /// The line the statement starts on (1-based, after leading comments);
    /// 0 when the entry is about something other than one statement.
    pub line: usize,
    /// Why it was not analysed.
    pub reason: String,
}

impl fmt::Display for UnanalysedStatement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            0 => write!(formatter, "{}: {}", self.file_name, self.reason),
            line => write!(formatter, "{}:{line}: {}", self.file_name, self.reason),
        }
    }
}

/// What a migration's SQL defines and uses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MigrationAnalysis {
    /// Objects the migration creates, alters, renames or drops.
    pub defines: BTreeSet<Definition>,
    /// Objects it references without defining them.
    pub uses: BTreeSet<SqlObject>,
    /// Statements whose effects are not (fully) known; when not empty, the
    /// migration may have dependencies the analysis does not see.
    pub unanalysed: Vec<UnanalysedStatement>,
    /// Names of the common table expressions (`WITH name AS ...`) of its
    /// statements. They are recorded as table uses too (a CTE hides a table
    /// of its name only in part of a statement), so an unqualified "table"
    /// of one of these names may be the CTE, not a table.
    pub common_table_expressions: BTreeSet<String>,
}

impl MigrationAnalysis {
    /// Whether every statement was analysed.
    pub fn is_complete(&self) -> bool {
        self.unanalysed.is_empty()
    }

    /// The statements that control transactions. A `COMMIT` in a migration
    /// file would commit the runner's transaction halfway, so the migration's
    /// state could no longer be trusted after a crash; `verify` fails on these.
    pub fn transaction_control(&self) -> impl Iterator<Item = &UnanalysedStatement> {
        self.unanalysed.iter().filter(|statement| statement.reason == TRANSACTION_CONTROL)
    }

    /// Whether the migration defines `object` with any change.
    #[cfg(test)]
    pub fn defines_object(&self, object: &SqlObject) -> bool {
        self.defines.iter().any(|definition| &definition.object == object)
    }
}

/// The reason given for transaction control statements (`BEGIN`, `COMMIT`,
/// `ROLLBACK`, `SAVEPOINT`, ...), which must never appear in a migration
/// file; see [`MigrationAnalysis::transaction_control`].
pub const TRANSACTION_CONTROL: &str = "transaction control (BEGIN, COMMIT, ROLLBACK, SAVEPOINT, ...) must not \
    appear in a migration file: the runner runs it inside its own transaction, together with the state update";

/// Whether this build can analyse SQL (the `sql-analysis` feature).
pub const ANALYSIS_AVAILABLE: bool = cfg!(feature = "sql-analysis");

/// The reason given for every file when [`ANALYSIS_AVAILABLE`] is false.
#[cfg_attr(feature = "sql-analysis", allow(dead_code))]
pub const ANALYSIS_NOT_BUILT: &str = "not analysed: built without the `sql-analysis` feature";

/// Analyse the SQL a migration runs, given as `(file_name, sql)` in run order
/// (normally the up direction's pre files, then its post files).
///
/// Never fails: problems end up in [`MigrationAnalysis::unanalysed`].
/// Without the `sql-analysis` feature, every file is reported there.
pub fn analyse_migration(files: &[(&str, &str)]) -> MigrationAnalysis {
    #[cfg(feature = "sql-analysis")]
    {
        let mut collector = statement::Collector::default();
        for (file_name, sql) in files {
            collector.analyse_file(file_name, sql);
        }
        collector.finish()
    }
    #[cfg(not(feature = "sql-analysis"))]
    {
        let unanalysed = files
            .iter()
            .map(|(file_name, _)| UnanalysedStatement {
                file_name: (*file_name).to_owned(),
                line: 0,
                reason: ANALYSIS_NOT_BUILT.to_owned(),
            })
            .collect();
        MigrationAnalysis { unanalysed, ..MigrationAnalysis::default() }
    }
}

#[cfg(all(test, feature = "sql-analysis"))]
mod tests;
