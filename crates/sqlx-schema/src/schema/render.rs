//! Rendering a [`DatabaseSchema`] as SQL that builds it on an empty
//! database.
//!
//! Order: schemas and extensions; then types, sequences, functions,
//! tables (with their constraints other than foreign keys) and views in
//! dependency order; then what belongs to tables and views (sequence
//! owners, indexes, replica identities, foreign keys, triggers, row-level
//! security, policies), which can only need objects created before;
//! materialized views are created `WITH NO DATA` and filled at the end,
//! each after the materialized views it may read ([`refreshes`]), and one
//! holding no rows that such a view reads is emptied again after it.
//! Function bodies are not checked while the script runs
//! (`check_function_bodies`), as `pg_dump` does, since a function written
//! in SQL may use a table created after it. A `BEGIN ATOMIC` body is
//! checked, and makes a cycle when a default or check of the table it
//! reads (or the default or a check of a domain that table uses) calls
//! it: the table or domain is created without those parts, which are
//! added once the function exists, as `pg_dump` does. When the table
//! still needs the function without them (a partition key or generated
//! column calls it, neither of which can be added later), the function is
//! created first as a placeholder (same signature, a PL/pgSQL body
//! returning a fixed value) and replaced by its real definition once the table
//! exists, which `pg_dump` does not do. Only when the function's own
//! signature needs what is missing is rendering refused
//! ([`DependencyCycle`]) instead of returning SQL that fails.
//!
//! The SQL is never trusted unchecked: commands build it on a scratch
//! database and compare the result with the schema it came from.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::quote;
use super::{
    Column, ConstraintKind, DatabaseSchema, GeneratedKind, IdentityKind, NamedStatement, Policy, QualifiedName,
    ReplicaIdentity, RoutineKind, SequenceOptions, Table, View,
};

/// The SQL of a schema, and what it could not render.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RenderedSchema {
    /// Statements, each ending with `;`, separated by blank lines.
    pub sql: String,
    /// Objects the SQL leaves out ([`DatabaseSchema::unsupported`]).
    pub not_rendered: Vec<String>,
}

impl fmt::Display for RenderedSchema {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.sql)
    }
}

/// Column defaults and constraints left out of a table's or domain's
/// `CREATE` and added after it, because they close a dependency cycle.
#[derive(Default)]
struct LeftOut {
    column_defaults: BTreeSet<String>,
    constraints: BTreeSet<String>,
    /// A domain's default.
    domain_default: bool,
}

/// An object created in the dependency-ordered part, or a part of one
/// added later.
enum Creatable<'schema> {
    Enum(&'schema super::EnumType),
    Domain(&'schema super::Domain, LeftOut),
    Composite(&'schema super::CompositeType),
    Sequence(&'schema super::Sequence),
    Function(&'schema super::Function),
    /// A function created first with a body that does nothing, replaced by
    /// its real definition once what that needs exists, with the needs of
    /// its signature.
    FunctionPlaceholder(&'schema super::Function, Vec<String>, String),
    Table(&'schema Table, LeftOut),
    View(&'schema View),
    /// A column default left out of its table's `CREATE TABLE`.
    ColumnDefault(&'schema Table, &'schema Column),
    /// A check or exclusion constraint left out of its table's `CREATE`.
    TableConstraint(&'schema Table, &'schema super::Constraint),
    /// A constraint left out of its domain's `CREATE DOMAIN`.
    DomainConstraint(&'schema super::Domain, &'schema super::DomainConstraint),
    /// A default left out of its domain's `CREATE DOMAIN`.
    DomainDefault(&'schema super::Domain),
}

/// What `needs` has for `name` (nothing when it has no entry).
pub(super) fn needs_of<'map>(needs: &'map BTreeMap<String, Vec<String>>, name: &str) -> &'map [String] {
    needs.get(name).map_or(&[], Vec::as_slice)
}

impl<'schema> Creatable<'schema> {
    /// Kinds created first when nothing else decides.
    fn rank(&self) -> u8 {
        match self {
            Creatable::Enum(_) => 0,
            Creatable::Domain(..) => 1,
            Creatable::Composite(_) => 2,
            Creatable::Sequence(_) => 3,
            Creatable::Function(_) | Creatable::FunctionPlaceholder(..) => 4,
            Creatable::Table(..) => 5,
            Creatable::View(_) => 6,
            Creatable::ColumnDefault(..)
            | Creatable::TableConstraint(..)
            | Creatable::DomainConstraint(..)
            | Creatable::DomainDefault(_) => 7,
        }
    }

    fn depends_on(&self) -> &[String] {
        match self {
            Creatable::Domain(domain, _) => &domain.depends_on,
            Creatable::Composite(composite) => &composite.depends_on,
            Creatable::Function(function) => &function.depends_on,
            Creatable::FunctionPlaceholder(_, needs, _) => needs,
            Creatable::Table(table, _) => &table.depends_on,
            Creatable::View(view) => &view.depends_on,
            Creatable::ColumnDefault(table, column) => needs_of(&table.defaults_depend_on, &column.name),
            Creatable::TableConstraint(table, constraint) => needs_of(&table.constraints_depend_on, &constraint.name),
            Creatable::DomainConstraint(domain, constraint) => {
                needs_of(&domain.constraints_depend_on, &constraint.name)
            }
            Creatable::DomainDefault(domain) => &domain.default_depends_on,
            Creatable::Enum(_) | Creatable::Sequence(_) => &[],
        }
    }

    /// A table or domain that is not ready (`unmet` tells which needs are
    /// not created yet) without the column defaults and constraints whose
    /// needs cover all its unmet ones, and those parts, to add later: how
    /// `pg_dump` breaks a cycle through a `BEGIN ATOMIC` function body
    /// (the table needs the function for a default or check, the function
    /// needs the table). `None` when leaving them out cannot help.
    fn without_parts_closing_a_cycle(
        &self,
        unmet: impl Fn(&String) -> bool,
    ) -> Option<(Creatable<'schema>, Vec<Creatable<'schema>>)> {
        let closes_cycle = |needs: &[String]| needs.iter().any(&unmet);
        // What it needs without the parts left out: its own needs and its
        // other parts' (a generated column's, a partition key's).
        let (left_out, parts, still_needs): (_, Vec<Creatable<'schema>>, Vec<&String>) = match *self {
            Creatable::Table(table, _) => {
                let defaults: Vec<&Column> = table
                    .columns
                    .iter()
                    .filter(|column| {
                        column.default.is_some()
                            && column.generated.is_none()
                            && column.identity.is_none()
                            && closes_cycle(needs_of(&table.defaults_depend_on, &column.name))
                    })
                    .collect();
                let constraints: Vec<&super::Constraint> = table
                    .constraints
                    .iter()
                    .filter(|constraint| {
                        matches!(constraint.kind, ConstraintKind::Check | ConstraintKind::Exclusion)
                            && closes_cycle(needs_of(&table.constraints_depend_on, &constraint.name))
                    })
                    .collect();
                let left_out = LeftOut {
                    column_defaults: defaults.iter().map(|column| column.name.clone()).collect(),
                    constraints: constraints.iter().map(|constraint| constraint.name.clone()).collect(),
                    domain_default: false,
                };
                let parts = defaults
                    .into_iter()
                    .map(|column| Creatable::ColumnDefault(table, column))
                    .chain(constraints.into_iter().map(|constraint| Creatable::TableConstraint(table, constraint)))
                    .collect();
                let still_needs = table
                    .own_depends_on
                    .iter()
                    .chain(
                        table
                            .defaults_depend_on
                            .iter()
                            .filter(|(column, _)| !left_out.column_defaults.contains(*column))
                            .flat_map(|(_, needs)| needs),
                    )
                    .chain(
                        table
                            .constraints_depend_on
                            .iter()
                            .filter(|(constraint, _)| !left_out.constraints.contains(*constraint))
                            .flat_map(|(_, needs)| needs),
                    )
                    .collect();
                (Creatable::Table(table, left_out), parts, still_needs)
            }
            Creatable::Domain(domain, _) => {
                let constraints: Vec<&super::DomainConstraint> = domain
                    .constraints
                    .iter()
                    .filter(|constraint| closes_cycle(needs_of(&domain.constraints_depend_on, &constraint.name)))
                    .collect();
                let default_left_out = domain.default.is_some() && closes_cycle(&domain.default_depends_on);
                let left_out = LeftOut {
                    column_defaults: BTreeSet::new(),
                    constraints: constraints.iter().map(|constraint| constraint.name.clone()).collect(),
                    domain_default: default_left_out,
                };
                let parts = constraints
                    .into_iter()
                    .map(|constraint| Creatable::DomainConstraint(domain, constraint))
                    .chain(default_left_out.then_some(Creatable::DomainDefault(domain)))
                    .collect();
                let still_needs = domain
                    .own_depends_on
                    .iter()
                    .chain(
                        domain
                            .constraints_depend_on
                            .iter()
                            .filter(|(constraint, _)| !left_out.constraints.contains(*constraint))
                            .flat_map(|(_, needs)| needs),
                    )
                    .chain(domain.default_depends_on.iter().filter(|_| !default_left_out))
                    .collect();
                (Creatable::Domain(domain, left_out), parts, still_needs)
            }
            _ => return None,
        };
        let ready = !still_needs.into_iter().any(unmet);
        (!parts.is_empty() && ready).then_some((left_out, parts))
    }

    /// A placeholder for a function (not a procedure) whose real
    /// definition is not ready: same name, parameters and result, a
    /// PL/pgSQL body (never inlined) returning a fixed value,
    /// `IMMUTABLE` (as a generated column or partition key requires; the
    /// real definition sets its own). It needs what its signature names:
    /// the function's needs whose name its header mentions as a word (a
    /// false need only keeps the cycle). `None` when no value other than
    /// null is known for its result and `schema` has a partitioned table:
    /// PostgreSQL evaluates an immutable call with constant arguments while
    /// creating the table, and `x + NULL` would make its key a constant,
    /// which it refuses (whether a key reaches the function, maybe through
    /// other functions, is not known for sure).
    fn placeholder(&self, schema: &DatabaseSchema) -> Option<Creatable<'schema>> {
        let Creatable::Function(function) = *self else { return None };
        if function.kind != RoutineKind::Function {
            return None;
        }
        let header = function_header(&function.definition);
        let value = placeholder_value(schema, &header);
        if value.is_none() && schema.tables.iter().any(|table| table.partition_key.is_some()) {
            return None;
        }
        let text = header.join("\n");
        let needs = function.depends_on.iter().filter(|need| mentions_word(&text, &need_name(need))).cloned().collect();
        let body = match value {
            PlaceholderValue::Bare => "RETURN;".to_owned(),
            PlaceholderValue::Value(value) => format!("RETURN {value};"),
            PlaceholderValue::Null => "RETURN NULL;".to_owned(),
        };
        let sql = format!("{text}\n LANGUAGE plpgsql\n IMMUTABLE\nAS $placeholder$BEGIN {body} END$placeholder$;");
        Some(Creatable::FunctionPlaceholder(function, needs, sql))
    }

    /// `ALTER ...` undoing a part added later (the down SQL of a diff).
    fn undo_part(&self) -> Option<String> {
        match self {
            Creatable::ColumnDefault(table, column) => Some(format!(
                "ALTER TABLE {} ALTER COLUMN {} DROP DEFAULT;",
                table.name.sql(),
                quote::identifier(&column.name)
            )),
            Creatable::TableConstraint(table, constraint) => Some(format!(
                "ALTER TABLE {} DROP CONSTRAINT {};",
                table.name.sql(),
                quote::identifier(&constraint.name)
            )),
            Creatable::DomainConstraint(domain, constraint) => Some(format!(
                "ALTER DOMAIN {} DROP CONSTRAINT {};",
                domain.name.sql(),
                quote::identifier(&constraint.name)
            )),
            Creatable::DomainDefault(domain) => Some(format!("ALTER DOMAIN {} DROP DEFAULT;", domain.name.sql())),
            _ => None,
        }
    }

    fn sql(&self) -> String {
        match self {
            Creatable::Enum(enumeration) => {
                let labels: Vec<String> = enumeration.labels.iter().map(|label| quote::literal(label)).collect();
                format!("CREATE TYPE {} AS ENUM ({});", enumeration.name.sql(), labels.join(", "))
            }
            Creatable::Domain(domain, left_out) => {
                let mut sql = format!("CREATE DOMAIN {} AS {}", domain.name.sql(), domain.base_type);
                if let Some(collation) = &domain.collation {
                    sql.push_str(&format!(" COLLATE {collation}"));
                }
                if let Some(default) = domain.default.as_ref().filter(|_| !left_out.domain_default) {
                    sql.push_str(&format!(" DEFAULT {default}"));
                }
                if domain.not_null {
                    sql.push_str(" NOT NULL");
                }
                // A constraint not validated can only be added afterwards.
                let (later, now): (Vec<_>, Vec<_>) = domain
                    .constraints
                    .iter()
                    .filter(|constraint| !left_out.constraints.contains(&constraint.name))
                    .partition(|constraint| constraint.definition.ends_with(" NOT VALID"));
                for constraint in now {
                    sql.push_str(&format!(
                        "\n    CONSTRAINT {} {}",
                        quote::identifier(&constraint.name),
                        constraint.definition
                    ));
                }
                sql.push(';');
                for constraint in later {
                    sql.push_str(&format!(
                        "\nALTER DOMAIN {} ADD CONSTRAINT {} {};",
                        domain.name.sql(),
                        quote::identifier(&constraint.name),
                        constraint.definition
                    ));
                }
                sql
            }
            Creatable::Composite(composite) => {
                let attributes: Vec<String> = composite
                    .attributes
                    .iter()
                    .map(|attribute| {
                        format!(
                            "    {} {}{}",
                            quote::identifier(&attribute.name),
                            attribute.data_type,
                            attribute
                                .collation
                                .as_ref()
                                .map(|collation| format!(" COLLATE {collation}"))
                                .unwrap_or_default()
                        )
                    })
                    .collect();
                format!("CREATE TYPE {} AS (\n{}\n);", composite.name.sql(), attributes.join(",\n"))
            }
            Creatable::Sequence(sequence) => format!(
                "CREATE SEQUENCE {}{};",
                sequence.name.sql(),
                sequence_clauses(&sequence.data_type, &sequence.options, true)
            ),
            Creatable::Function(function) => {
                let mut sql = function.definition.trim_end().to_owned();
                if !sql.ends_with(';') {
                    sql.push(';');
                }
                sql
            }
            Creatable::FunctionPlaceholder(_, _, sql) => sql.clone(),
            Creatable::Table(table, left_out) => {
                // Its constraints other than foreign keys come with it: a
                // view grouping by its primary key, or a function body
                // checked when created using `ON CONFLICT`, needs them.
                let mut statements = vec![create_table(table, &left_out.column_defaults)];
                statements.extend(
                    table
                        .constraints
                        .iter()
                        .filter(|constraint| {
                            constraint.kind != ConstraintKind::ForeignKey
                                && !left_out.constraints.contains(&constraint.name)
                        })
                        .map(|constraint| add_constraint(table, constraint)),
                );
                statements.join("\n")
            }
            Creatable::View(view) => create_view_empty(view),
            Creatable::ColumnDefault(table, column) => format!(
                "ALTER TABLE {} ALTER COLUMN {} SET DEFAULT {};",
                table.name.sql(),
                quote::identifier(&column.name),
                column.default.as_deref().unwrap_or("NULL")
            ),
            Creatable::TableConstraint(table, constraint) => add_constraint(table, constraint),
            Creatable::DomainConstraint(domain, constraint) => format!(
                "ALTER DOMAIN {} ADD CONSTRAINT {} {};",
                domain.name.sql(),
                quote::identifier(&constraint.name),
                constraint.definition
            ),
            Creatable::DomainDefault(domain) => format!(
                "ALTER DOMAIN {} SET DEFAULT {};",
                domain.name.sql(),
                domain.default.as_deref().unwrap_or("NULL")
            ),
        }
    }
}

/// `AS type START WITH ...`, leaving out what PostgreSQL would choose
/// anyway, so the SQL stays readable.
fn sequence_clauses(data_type: &str, options: &SequenceOptions, with_type: bool) -> String {
    let defaults = SequenceOptions::defaults(data_type, options.increment);
    let mut clauses = Vec::new();
    if with_type && data_type != "bigint" {
        clauses.push(format!("AS {data_type}"));
    }
    if options.start != defaults.start {
        clauses.push(format!("START WITH {}", options.start));
    }
    if options.increment != 1 {
        clauses.push(format!("INCREMENT BY {}", options.increment));
    }
    if options.min_value != defaults.min_value {
        clauses.push(format!("MINVALUE {}", options.min_value));
    }
    if options.max_value != defaults.max_value {
        clauses.push(format!("MAXVALUE {}", options.max_value));
    }
    if options.cache != 1 {
        clauses.push(format!("CACHE {}", options.cache));
    }
    if options.cycle {
        clauses.push("CYCLE".to_owned());
    }
    if clauses.is_empty() { String::new() } else { format!(" {}", clauses.join(" ")) }
}

/// A column as it appears in `CREATE TABLE` or `ADD COLUMN`.
pub(super) fn column_definition(column: &Column) -> String {
    let mut sql = format!("{} {}", quote::identifier(&column.name), column.data_type);
    if let Some(collation) = &column.collation {
        sql.push_str(&format!(" COLLATE {collation}"));
    }
    if let Some(default) = &column.default {
        sql.push_str(&format!(" DEFAULT {default}"));
    }
    if let Some(generated) = &column.generated {
        let kind = match generated.kind {
            GeneratedKind::Stored => "STORED",
            GeneratedKind::Virtual => "VIRTUAL",
        };
        sql.push_str(&format!(" GENERATED ALWAYS AS ({}) {kind}", generated.expression));
    }
    if let Some(identity) = &column.identity {
        let kind = match identity.kind {
            IdentityKind::Always => "ALWAYS",
            IdentityKind::ByDefault => "BY DEFAULT",
        };
        let options = sequence_clauses(&column.data_type, &identity.options, false);
        let options = if options.is_empty() { String::new() } else { format!(" ({})", options.trim_start()) };
        sql.push_str(&format!(" GENERATED {kind} AS IDENTITY{options}"));
    }
    if column.not_null {
        sql.push_str(" NOT NULL");
    }
    sql
}

/// `CREATE TABLE`, the columns in `without_default` without their default.
pub(super) fn create_table(table: &Table, without_default: &BTreeSet<String>) -> String {
    let unlogged = if table.unlogged { "UNLOGGED " } else { "" };
    let mut sql = match &table.partition_of {
        Some(partition) => {
            format!(
                "CREATE {unlogged}TABLE {} PARTITION OF {} {}",
                table.name.sql(),
                partition.parent.sql(),
                partition.bound
            )
        }
        None => {
            let columns: Vec<String> = table
                .columns
                .iter()
                .map(|column| {
                    if without_default.contains(&column.name) {
                        let column = Column { default: None, ..column.clone() };
                        format!("    {}", column_definition(&column))
                    } else {
                        format!("    {}", column_definition(column))
                    }
                })
                .collect();
            if columns.is_empty() {
                format!("CREATE {unlogged}TABLE {} ()", table.name.sql())
            } else {
                format!("CREATE {unlogged}TABLE {} (\n{}\n)", table.name.sql(), columns.join(",\n"))
            }
        }
    };
    if let Some(key) = &table.partition_key {
        sql.push_str(&format!(" PARTITION BY {key}"));
    }
    if !table.options.is_empty() {
        sql.push_str(&format!(" WITH ({})", table.options.join(", ")));
    }
    sql.push(';');
    sql
}

/// `CREATE [MATERIALIZED] VIEW`, a materialized view filled (running its
/// query) unless it is not populated.
pub(super) fn create_view(view: &View) -> String {
    let no_data = if view.populated { "" } else { " WITH NO DATA" };
    format!("{}{no_data};", create_view_without_end(view))
}

/// `CREATE [MATERIALIZED] VIEW`, a materialized view `WITH NO DATA`: its
/// query may call a function reading what is created after it (a function
/// body leaves no dependency to order by), so a rendered schema fills it
/// at the end ([`refreshes`]), as `pg_dump` does.
pub(super) fn create_view_empty(view: &View) -> String {
    let no_data = if view.materialized { " WITH NO DATA" } else { "" };
    format!("{}{no_data};", create_view_without_end(view))
}

fn create_view_without_end(view: &View) -> String {
    let kind = if view.materialized { "MATERIALIZED VIEW" } else { "VIEW" };
    let options = if view.options.is_empty() { String::new() } else { format!(" WITH ({})", view.options.join(", ")) };
    let definition = view.definition.trim().trim_end_matches(';');
    format!("CREATE {kind} {}{options} AS\n{definition}", view.name.sql())
}

/// The key of a view or materialized view, as the comparison names it.
fn view_key(view: &View) -> String {
    format!("{} {}", if view.materialized { "materialized view" } else { "view" }, view.name)
}

/// The lines of a `pg_get_functiondef` text before its language, options
/// and body: the `CREATE OR REPLACE FUNCTION name(parameters)` line and the
/// `RETURNS` line.
fn function_header(definition: &str) -> Vec<&str> {
    definition
        .lines()
        .take_while(|line| {
            let line = line.trim_start();
            !(line.starts_with("AS ")
                || line.starts_with("BEGIN")
                || line.starts_with("LANGUAGE")
                || line.starts_with("RETURN "))
        })
        .collect()
}

/// The last part of the name in a key (`table public.t` gives `t`,
/// `function public.f(integer, text)` gives `f`), without quotes, to look
/// for as a word.
fn need_name(key: &str) -> String {
    let name = key.split_once(' ').map_or(key, |(_, rest)| rest);
    let name = name.strip_prefix("view ").unwrap_or(name);
    let mut part = String::new();
    let mut quoted = false;
    for character in name.chars() {
        match character {
            '"' => quoted = !quoted,
            '.' if !quoted => part.clear(),
            '(' if !quoted => break,
            other => part.push(other),
        }
    }
    part
}

/// What a placeholder function returns.
enum PlaceholderValue {
    /// A plain `RETURN`: PL/pgSQL refuses a value where the result is
    /// void, a set or made of `OUT` parameters.
    Bare,
    /// A fixed value of the result type.
    Value(String),
    /// Null: no fixed value is known for the result type.
    Null,
}

impl PlaceholderValue {
    fn is_none(&self) -> bool {
        matches!(self, PlaceholderValue::Null)
    }
}

/// What a placeholder with this `pg_get_functiondef` header returns: a
/// value of its result type where one is known ([`value_of_type`]), so a
/// call PostgreSQL evaluates while creating what uses it does not turn the
/// expression around it into a constant.
fn placeholder_value(schema: &DatabaseSchema, header: &[&str]) -> PlaceholderValue {
    let returns = header.iter().map(|line| line.trim_start()).find_map(|line| line.strip_prefix("RETURNS "));
    let parameters = header.first().copied().unwrap_or_default();
    let Some(result) = returns else { return PlaceholderValue::Bare };
    if result == "void"
        || result.starts_with("SETOF ")
        || result.starts_with("TABLE(")
        || [" OUT ", "(OUT ", " INOUT ", "(INOUT "].iter().any(|mode| parameters.contains(mode))
    {
        return PlaceholderValue::Bare;
    }
    value_of_type(schema, result, 0).map_or(PlaceholderValue::Null, PlaceholderValue::Value)
}

/// A literal of type `data_type` (as `format_type` prints it) that is not
/// null and that every value of the type accepts: built-in scalar types,
/// arrays, ranges, an enum's first label, and a domain's base type's when
/// the domain has no checks (`NOT NULL` accepts it; `None` for other types).
fn value_of_type(schema: &DatabaseSchema, data_type: &str, depth: usize) -> Option<String> {
    if data_type.ends_with("[]") {
        return Some("'{}'".to_owned());
    }
    let printed = |name: &QualifiedName| {
        data_type == name.sql()
            || data_type
                == format!(
                    "{}.{}",
                    quote::identifier_ignoring_keywords(&name.schema),
                    quote::identifier_ignoring_keywords(&name.name)
                )
    };
    if let Some(enumeration) = schema.enums.iter().find(|enumeration| printed(&enumeration.name)) {
        return enumeration.labels.first().map(|label| quote::literal(label));
    }
    if let Some(domain) = schema.domains.iter().find(|domain| printed(&domain.name)) {
        // A check may refuse any value picked here.
        return (domain.constraints.is_empty() && depth < 8)
            .then(|| value_of_type(schema, &domain.base_type, depth + 1))
            .flatten();
    }
    // The type without modifiers: `numeric(10,2)`, `timestamp(3) with time zone`.
    let mut base = String::new();
    let mut nesting = 0;
    for character in data_type.chars() {
        match character {
            '(' => nesting += 1,
            ')' => nesting -= 1,
            other if nesting == 0 => base.push(other),
            _ => {}
        }
    }
    let base = base.split_whitespace().collect::<Vec<_>>().join(" ");
    let value = match base.as_str() {
        // One rather than zero: a key dividing by it, or taking its
        // logarithm, still builds.
        "smallint" | "integer" | "bigint" | "numeric" | "real" | "double precision" | "money" | "oid" => "1",
        // Text that also converts to a number or a boolean.
        "text" | "character varying" | "character" | "name" | "\"char\"" => "'1'",
        "bytea" | "tsvector" => "''",
        "boolean" => "false",
        "date" | "timestamp without time zone" | "timestamp with time zone" => "'epoch'",
        "time without time zone" | "time with time zone" => "'00:00'",
        "interval" => "'0'",
        "uuid" => "'00000000-0000-0000-0000-000000000000'",
        "json" | "jsonb" => "'null'",
        "inet" | "cidr" => "'0.0.0.0'",
        "macaddr" => "'00:00:00:00:00:00'",
        "int4range" | "int8range" | "numrange" | "daterange" | "tsrange" | "tstzrange" => "'empty'",
        "int4multirange" | "int8multirange" | "nummultirange" | "datemultirange" | "tsmultirange"
        | "tstzmultirange" => "'{}'",
        _ => return None,
    };
    Some(value.to_owned())
}

/// Whether `text` has `word` as a whole word, ignoring case (a function
/// body may spell an unquoted name in capitals). Conservative: a string or
/// another object of that name counts too, and `$` ends a word (a body
/// quoted `$function$...$function$` ends right after a name).
fn mentions_word(text: &str, word: &str) -> bool {
    let is_word = |character: char| character.is_alphanumeric() || character == '_';
    let (text, word) = (text.to_lowercase(), word.to_lowercase());
    if word.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(found) = text.get(start..).and_then(|rest| rest.find(&word)) {
        let position = start + found;
        let end = position + word.len();
        let before = text.get(..position).and_then(|before| before.chars().next_back());
        let after = text.get(end..).and_then(|after| after.chars().next());
        if !before.is_some_and(is_word) && !after.is_some_and(is_word) {
            return true;
        }
        start = end;
    }
    false
}

/// For each materialized view, the materialized views its query may read
/// (transitively): through the views and functions it depends on and, as
/// a function body leaves no dependency, any view, materialized view or
/// function whose name a function it reaches mentions. A false need only
/// orders refreshes differently; a missed one makes a refresh fail.
fn materialized_view_needs(schema: &DatabaseSchema) -> BTreeMap<String, BTreeSet<String>> {
    let views: BTreeMap<String, &View> = schema.views.iter().map(|view| (view_key(view), view)).collect();
    let named: Vec<(String, &str)> = schema
        .views
        .iter()
        .map(|view| (view_key(view), view.name.name.as_str()))
        .chain(
            schema
                .functions
                .iter()
                .map(|function| (format!("function {}", function.signature()), function.name.name.as_str())),
        )
        .collect();
    let function_reaches: BTreeMap<String, Vec<String>> = schema
        .functions
        .iter()
        .map(|function| {
            let mentioned =
                named.iter().filter(|(_, name)| mentions_word(&function.definition, name)).map(|(key, _)| key.clone());
            (
                format!("function {}", function.signature()),
                function.depends_on.iter().cloned().chain(mentioned).collect(),
            )
        })
        .collect();
    let mut needs = BTreeMap::new();
    for (key, view) in views.iter().filter(|(_, view)| view.materialized) {
        let mut reached: BTreeSet<String> = BTreeSet::new();
        let mut materialized: BTreeSet<String> = BTreeSet::new();
        let mut pending: Vec<String> = view.depends_on.clone();
        while let Some(next) = pending.pop() {
            if !reached.insert(next.clone()) {
                continue;
            }
            if let Some(reached_view) = views.get(&next) {
                if reached_view.materialized {
                    materialized.insert(next.clone());
                }
                pending.extend(reached_view.depends_on.iter().cloned());
            } else if let Some(further) = function_reaches.get(&next) {
                pending.extend(further.iter().cloned());
            }
        }
        materialized.remove(key);
        needs.insert(key.clone(), materialized);
    }
    needs
}

/// Filling materialized views created `WITH NO DATA`.
pub(super) struct Refreshes {
    /// `REFRESH MATERIALIZED VIEW` statements, in order.
    pub(super) statements: Vec<String>,
    /// Materialized views that hold rows in the schema but are left empty:
    /// one they read holds no rows and is not created here (keys).
    pub(super) left_empty: Vec<String>,
}

/// Filling the materialized views `created` here (`WITH NO DATA`) that
/// hold rows in `schema`, once everything their queries may reach exists:
/// each after the materialized views it needs ([`materialized_view_needs`]),
/// otherwise in creation order (also when the needs make a cycle). A
/// created one it needs that holds no rows is filled first too and
/// emptied again at the end (`WITH NO DATA`); one that needs a
/// materialized view in `unfilled` (holding no rows, not created here) is
/// left empty, as filling it would fail.
pub(super) fn refreshes(schema: &DatabaseSchema, created: &BTreeSet<String>, unfilled: &BTreeSet<String>) -> Refreshes {
    let needs = materialized_view_needs(schema);
    let no_needs = BTreeSet::new();
    let needs_of = |key: &String| needs.get(key).unwrap_or(&no_needs);
    let views: BTreeMap<String, &View> = schema
        .views
        .iter()
        .filter(|view| view.materialized)
        .map(|view| (view_key(view), view))
        .filter(|(key, _)| created.contains(key))
        .collect();
    let mut left_empty = Vec::new();
    let mut filled: BTreeSet<String> = BTreeSet::new();
    for key in views.iter().filter(|(_, view)| view.populated).map(|(key, _)| key) {
        if needs_of(key).iter().any(|needed| unfilled.contains(needed)) {
            left_empty.push(key.clone());
            continue;
        }
        filled.insert(key.clone());
        filled.extend(needs_of(key).iter().filter(|needed| views.contains_key(*needed)).cloned());
    }
    let mut remaining: Vec<String> = creation_keys(schema).into_iter().filter(|key| filled.contains(key)).collect();
    let mut order = Vec::new();
    while !remaining.is_empty() {
        let waits = |key: &String| remaining.iter().any(|other| other != key && needs_of(key).contains(other));
        let next = remaining.iter().position(|key| !waits(key)).unwrap_or(0);
        order.push(remaining.remove(next));
    }
    let ordered = || order.iter().filter_map(|key| views.get(key));
    let mut statements: Vec<String> =
        ordered().map(|view| format!("REFRESH MATERIALIZED VIEW {};", view.name.sql())).collect();
    statements.extend(
        ordered()
            .filter(|view| !view.populated)
            .map(|view| format!("REFRESH MATERIALIZED VIEW {} WITH NO DATA;", view.name.sql())),
    );
    Refreshes { statements, left_empty }
}

/// `CREATE POLICY`.
pub(super) fn create_policy(table: &Table, policy: &Policy) -> String {
    let roles: Vec<String> = policy
        .roles
        .iter()
        .map(|role| if role == "public" { "PUBLIC".to_owned() } else { quote::identifier(role) })
        .collect();
    let mut sql = format!(
        "CREATE POLICY {} ON {} AS {} FOR {} TO {}",
        quote::identifier(&policy.name),
        table.name.sql(),
        if policy.permissive { "PERMISSIVE" } else { "RESTRICTIVE" },
        policy.command,
        roles.join(", ")
    );
    if let Some(using) = &policy.using {
        sql.push_str(&format!(" USING ({using})"));
    }
    if let Some(check) = &policy.with_check {
        sql.push_str(&format!(" WITH CHECK ({check})"));
    }
    sql.push(';');
    sql
}

/// An index of a partitioned table (`partitioned`) is printed `ON ONLY`
/// (as when it was attached piece by piece); created on the parent, it
/// covers the partitions.
pub(super) fn create_index(partitioned: Option<&QualifiedName>, definition: &str) -> String {
    let definition = match partitioned.and_then(|table| without_only(table, definition)) {
        Some(rewritten) => rewritten,
        None => definition.to_owned(),
    };
    format!("{definition};")
}

/// `CREATE [UNIQUE] INDEX <name> ON ONLY <table> ...` as `... ON <table>
/// ...`: the clause right after the index's name (read as a token, so a
/// name holding the clause's text is not taken for it), naming `table` as
/// this crate quotes it or as a server without its newer keywords does
/// (PostgreSQL 13-16 print `public.merge_action` unquoted). `None` when
/// the definition is not of that form.
fn without_only(table: &QualifiedName, definition: &str) -> Option<String> {
    let (create, rest) = ["CREATE UNIQUE INDEX ", "CREATE INDEX "]
        .into_iter()
        .find_map(|create| definition.strip_prefix(create).map(|rest| (create, rest)))?;
    let name_length = identifier_token_length(rest)?;
    let (name, rest) = rest.split_at(name_length);
    let rest = rest.strip_prefix(" ON ONLY ")?;
    let spellings = [
        table.sql(),
        format!(
            "{}.{}",
            quote::identifier_ignoring_keywords(&table.schema),
            quote::identifier_ignoring_keywords(&table.name)
        ),
    ];
    let spelling = spellings.iter().find(|spelling| rest.starts_with(&format!("{spelling} ")))?;
    Some(format!("{create}{name} ON {spelling}{}", &rest[spelling.len()..]))
}

/// The length of the identifier `text` starts with: a quoted one (with
/// `""` inside) or a plain word up to the next space.
fn identifier_token_length(text: &str) -> Option<usize> {
    let Some(quoted) = text.strip_prefix('"') else {
        return text.find(' ').filter(|length| *length > 0);
    };
    let mut position = 0;
    loop {
        let close = quoted[position..].find('"')? + position;
        if quoted[close + 1..].starts_with('"') {
            position = close + 2;
        } else {
            // The opening quote, the text, the closing quote.
            return Some(close + 2);
        }
    }
}

/// `ALTER TABLE ... ADD CONSTRAINT`.
pub(super) fn add_constraint(table: &Table, constraint: &super::Constraint) -> String {
    format!(
        "ALTER TABLE {} ADD CONSTRAINT {} {};",
        table.name.sql(),
        quote::identifier(&constraint.name),
        constraint.definition
    )
}

/// `ALTER TABLE ... REPLICA IDENTITY`, setting `identity` (`None`: the
/// default).
pub(super) fn set_replica_identity(table: &QualifiedName, identity: Option<&ReplicaIdentity>) -> String {
    let clause = identity.map_or_else(|| "DEFAULT".to_owned(), ReplicaIdentity::clause);
    format!("ALTER TABLE {} REPLICA IDENTITY {clause};", table.sql())
}

/// Row-level security statements of a table.
pub(super) fn row_security(table: &Table) -> Vec<String> {
    let Some(security) = table.row_security else { return Vec::new() };
    let mut statements = Vec::new();
    if security.enabled {
        statements.push(format!("ALTER TABLE {} ENABLE ROW LEVEL SECURITY;", table.name.sql()));
    }
    if security.forced {
        statements.push(format!("ALTER TABLE {} FORCE ROW LEVEL SECURITY;", table.name.sql()));
    }
    statements
}

/// `CREATE TRIGGER` (or `CREATE CONSTRAINT TRIGGER`) as printed, and the
/// `ALTER TABLE` that makes it fire as it should when that is not as
/// created.
pub(super) fn create_trigger(relation: &QualifiedName, trigger: &NamedStatement) -> String {
    let mut sql = format!("{};", trigger.definition.trim_end_matches(';'));
    if let Some(firing) = trigger.firing {
        sql.push_str(&format!(
            "\nALTER TABLE {} {} TRIGGER {};",
            relation.sql(),
            firing.clause(),
            quote::identifier(&trigger.name)
        ));
    }
    sql
}

/// Objects that need each other in a way no order of `CREATE` statements
/// satisfies, even with parts added later and placeholder functions: a
/// function reading a table, called by what the table cannot be created
/// without (its partition key, a generated column), whose own signature
/// (parameter or result types) needs an object of the cycle.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
#[error(
    "the schema cannot be rendered as SQL: a dependency cycle that neither a default or constraint added later nor a \
     placeholder function breaks: {}",
    cycle_text(.objects)
)]
pub struct DependencyCycle {
    /// The objects of the cycle (keys as [`DatabaseSchema::compare`] names
    /// them), each needing the next and the last the first.
    pub objects: Vec<String>,
}

fn cycle_text(objects: &[String]) -> String {
    let mut text = objects.join(" needs ");
    if let Some(first) = objects.first() {
        text.push_str(&format!(" needs {first}"));
    }
    crate::error::printable(&text)
}

/// The dependency-ordered objects, and the cycles no part added later
/// breaks (each taken in the order of kind and key).
struct CreationOrder<'schema> {
    objects: Vec<Creatable<'schema>>,
    cycles: Vec<DependencyCycle>,
}

/// A cycle among `remaining`, none of which is ready (each has a need
/// that `unmet` tells is in `remaining`): from the first, follow the
/// first unmet need until an object comes again.
fn cycle_among(remaining: &[(String, Creatable<'_>)], unmet: impl Fn(&String) -> bool) -> DependencyCycle {
    let mut path: Vec<usize> = Vec::new();
    let mut current = 0;
    loop {
        if let Some(start) = path.iter().position(|index| *index == current) {
            path.drain(..start);
            break;
        }
        path.push(current);
        let Some((_, object)) = remaining.get(current) else { break };
        let next = object
            .depends_on()
            .iter()
            .filter(|need| unmet(need))
            .find_map(|need| remaining.iter().position(|(key, _)| key == need));
        let Some(next) = next else { break };
        current = next;
    }
    DependencyCycle {
        objects: path.into_iter().filter_map(|index| remaining.get(index)).map(|(key, _)| key.clone()).collect(),
    }
}

impl DatabaseSchema {
    /// The objects that [`DatabaseSchema::render_sql`] creates in
    /// dependency order, in that order.
    fn creation_order(&self) -> Vec<Creatable<'_>> {
        self.ordered_creation().objects
    }

    /// The dependency cycles [`DatabaseSchema::render_sql`] cannot break.
    pub(super) fn unbreakable_cycles(&self) -> Vec<DependencyCycle> {
        self.ordered_creation().cycles
    }

    fn ordered_creation(&self) -> CreationOrder<'_> {
        let mut objects: BTreeMap<String, Creatable<'_>> = BTreeMap::new();
        for item in &self.enums {
            objects.insert(format!("enum {}", item.name), Creatable::Enum(item));
        }
        for item in &self.domains {
            objects.insert(format!("domain {}", item.name), Creatable::Domain(item, LeftOut::default()));
        }
        for item in &self.composite_types {
            objects.insert(format!("type {}", item.name), Creatable::Composite(item));
        }
        for item in &self.sequences {
            objects.insert(format!("sequence {}", item.name), Creatable::Sequence(item));
        }
        for item in &self.functions {
            objects.insert(format!("function {}", item.signature()), Creatable::Function(item));
        }
        for item in &self.tables {
            objects.insert(format!("table {}", item.name), Creatable::Table(item, LeftOut::default()));
        }
        for item in &self.views {
            let kind = if item.materialized { "materialized view" } else { "view" };
            objects.insert(format!("{kind} {}", item.name), Creatable::View(item));
        }
        // Repeatedly take the first object (by kind, then key) whose needs
        // are all created. A cycle (a function whose `BEGIN ATOMIC` body
        // reads a table, used by the table's default or check, or by the
        // default or a check of a domain the table uses) is broken by creating the
        // first table or domain that can be without the defaults and
        // constraints closing it, which are added once what they need
        // exists. Any other cycle (a partition key or generated column
        // calling such a function) is broken by a placeholder for one of
        // its functions; one that is not either is recorded, and falls
        // back to that order.
        let mut created: BTreeSet<String> = BTreeSet::new();
        let mut order = Vec::new();
        let mut cycles = Vec::new();
        let mut remaining: Vec<(String, Creatable<'_>)> = objects.into_iter().collect();
        remaining.sort_by(|left, right| (left.1.rank(), &left.0).cmp(&(right.1.rank(), &right.0)));
        let keys: BTreeSet<String> = remaining.iter().map(|(key, _)| key.clone()).collect();
        while !remaining.is_empty() {
            let unmet = |need: &String| !created.contains(need) && keys.contains(need);
            let ready = remaining.iter().position(|(_, object)| !object.depends_on().iter().any(unmet));
            let split = match ready {
                Some(_) => None,
                None => remaining.iter().enumerate().find_map(|(index, (_, object))| {
                    object.without_parts_closing_a_cycle(unmet).map(|split| (index, split))
                }),
            };
            // No part added later helps (a partition key or generated
            // column calls the function): a function of the cycle whose
            // signature needs nothing missing is created first as a
            // placeholder, and its real definition replaces it once ready.
            let placeholder = match (ready, &split) {
                (None, None) => {
                    let cycle = cycle_among(&remaining, unmet);
                    // Preferably a function a table of the cycle calls
                    // itself (each object needs the next): what PostgreSQL
                    // evaluates while creating the table is then the
                    // placeholder's own value, not what a real function
                    // makes of another's placeholder (`(f())[1]` of `'{}'`
                    // is null again).
                    let count = cycle.objects.len();
                    let called_by_a_table = |index: usize| {
                        cycle.objects.get((index + count - 1) % count).is_some_and(|key| key.starts_with("table "))
                    };
                    let (first, rest): (Vec<_>, Vec<_>) =
                        cycle.objects.iter().enumerate().partition(|(index, _)| called_by_a_table(*index));
                    let candidates = first.into_iter().chain(rest).map(|(_, key)| key);
                    candidates.filter(|key| !created.contains(*key)).find_map(|key| {
                        remaining
                            .iter()
                            .find(|(other, _)| other == key)
                            .and_then(|(_, object)| object.placeholder(self))
                            .filter(|placeholder| !placeholder.depends_on().iter().any(unmet))
                            .map(|placeholder| (key.clone(), placeholder))
                    })
                }
                _ => None,
            };
            match (ready, split, placeholder) {
                (_, Some((index, (object, parts))), _) => {
                    let (key, _) = remaining.remove(index);
                    created.insert(key);
                    order.push(object);
                    remaining.extend(parts.into_iter().map(|part| (object_key(&part), part)));
                }
                (None, None, Some((key, placeholder))) => {
                    // The real definition stays, and is ready once what its
                    // body reads exists; what calls the function is ready now.
                    created.insert(key);
                    order.push(placeholder);
                }
                (ready, None, _) => {
                    if ready.is_none() {
                        cycles.push(cycle_among(&remaining, unmet));
                    }
                    let (key, object) = remaining.remove(ready.unwrap_or(0));
                    created.insert(key);
                    order.push(object);
                }
            }
        }
        CreationOrder { objects: order, cycles }
    }

    /// SQL that builds this schema on an empty database (where `public`
    /// and `plpgsql` already exist). Objects it cannot describe are left
    /// out and listed in [`RenderedSchema::not_rendered`].
    ///
    /// # Errors
    ///
    /// [`DependencyCycle`] when objects need each other in a way no order
    /// of statements satisfies (no SQL that fails is returned).
    pub fn render_sql(&self) -> Result<RenderedSchema, DependencyCycle> {
        let mut statements: Vec<String> = Vec::new();
        if !self.functions.is_empty() {
            statements.push("SET LOCAL check_function_bodies = off;".to_owned());
        }
        for schema in self.schemas.iter().filter(|schema| *schema != "public") {
            statements.push(format!("CREATE SCHEMA {};", quote::identifier(schema)));
        }
        for extension in extension_order(self).into_iter().filter(|extension| extension.name != "plpgsql") {
            statements.push(format!(
                "CREATE EXTENSION IF NOT EXISTS {} WITH SCHEMA {};",
                quote::identifier(&extension.name),
                quote::identifier(&extension.schema)
            ));
        }
        let CreationOrder { objects: order, cycles } = self.ordered_creation();
        if let Some(cycle) = cycles.into_iter().next() {
            return Err(cycle);
        }
        statements.extend(order.iter().map(Creatable::sql));
        for sequence in &self.sequences {
            if let Some(owner) = &sequence.owned_by {
                statements.push(format!(
                    "ALTER SEQUENCE {} OWNED BY {}.{};",
                    sequence.name.sql(),
                    owner.table.sql(),
                    quote::identifier(&owner.column)
                ));
            }
        }
        for table in &self.tables {
            for index in &table.indexes {
                statements.push(create_index(table.partition_key.as_ref().map(|_| &table.name), &index.definition));
            }
        }
        for view in &self.views {
            for index in &view.indexes {
                statements.push(create_index(None, &index.definition));
            }
        }
        for table in &self.tables {
            if let Some(identity) = &table.replica_identity {
                statements.push(set_replica_identity(&table.name, Some(identity)));
            }
        }
        for view in &self.views {
            if let Some(identity) = &view.replica_identity {
                statements.push(set_replica_identity(&view.name, Some(identity)));
            }
        }
        for table in &self.tables {
            for constraint in
                table.constraints.iter().filter(|constraint| constraint.kind == ConstraintKind::ForeignKey)
            {
                statements.push(add_constraint(table, constraint));
            }
        }
        for table in &self.tables {
            statements.extend(table.triggers.iter().map(|trigger| create_trigger(&table.name, trigger)));
        }
        for view in &self.views {
            statements.extend(view.triggers.iter().map(|trigger| create_trigger(&view.name, trigger)));
        }
        for table in &self.tables {
            statements.extend(row_security(table));
            statements.extend(table.policies.iter().map(|policy| create_policy(table, policy)));
        }
        // Materialized views filled last, once everything their queries
        // may reach exists, each after those it reads.
        let materialized: BTreeSet<String> = self.views.iter().filter(|view| view.materialized).map(view_key).collect();
        statements.extend(refreshes(self, &materialized, &BTreeSet::new()).statements);
        let mut sql = statements.join("\n\n");
        if !sql.is_empty() {
            sql.push('\n');
        }
        Ok(RenderedSchema { sql, not_rendered: self.unsupported.iter().map(ToString::to_string).collect() })
    }
}

/// Extensions in the order they can be created: each after those it
/// requires (by name otherwise).
pub(super) fn extension_order(schema: &DatabaseSchema) -> Vec<&super::Extension> {
    let names: BTreeSet<&str> = schema.extensions.iter().map(|extension| extension.name.as_str()).collect();
    let mut created: BTreeSet<&str> = BTreeSet::new();
    let mut remaining: Vec<&super::Extension> = schema.extensions.iter().collect();
    let mut order = Vec::new();
    while !remaining.is_empty() {
        let ready = remaining.iter().position(|extension| {
            extension
                .requires
                .iter()
                .all(|required| created.contains(required.as_str()) || !names.contains(required.as_str()))
        });
        let extension = remaining.remove(ready.unwrap_or(0));
        created.insert(&extension.name);
        order.push(extension);
    }
    order
}

/// `DROP ...` of a function or procedure (for diffs).
pub(super) fn drop_routine(function: &super::Function) -> String {
    let kind = match function.kind {
        RoutineKind::Function => "FUNCTION",
        RoutineKind::Procedure => "PROCEDURE",
    };
    format!("DROP {kind} {}({});", function.name.sql(), function.arguments)
}

/// The `CREATE` statement of a type, sequence, function, table or view
/// (for diffs), without the parts [`parts_added_later`] adds.
pub(super) fn create_statement(schema: &DatabaseSchema, key: &str) -> Option<String> {
    schema.creation_order().into_iter().find(|object| object_key(object) == key).map(|object| object.sql())
}

/// The placeholder created for function `key` before its real definition
/// (which then replaces it), as (key, SQL), when the dependency order needs
/// one (for diffs).
pub(super) fn placeholder_for(schema: &DatabaseSchema, key: &str) -> Option<(String, String)> {
    schema.creation_order().into_iter().find_map(|object| match object {
        Creatable::FunctionPlaceholder(function, ..) if format!("function {}", function.signature()) == key => {
            Some((object_key(&object), object.sql()))
        }
        _ => None,
    })
}

/// `CREATE DOMAIN` of `domain` with all its constraints and its default
/// (for diffs).
pub(super) fn create_domain(domain: &super::Domain) -> String {
    Creatable::Domain(domain, LeftOut::default()).sql()
}

/// `CREATE TYPE ... AS (...)` of `composite` (for diffs).
pub(super) fn create_composite_type(composite: &super::CompositeType) -> String {
    Creatable::Composite(composite).sql()
}

/// The column defaults and constraints of the table or domain `key` that
/// are added after it, as (key, up SQL, down SQL) (for diffs).
pub(super) fn parts_added_later(schema: &DatabaseSchema, key: &str) -> Vec<(String, String, String)> {
    schema
        .creation_order()
        .iter()
        .filter(|part| part_owner(part).as_deref() == Some(key))
        .filter_map(|part| part.undo_part().map(|undo| (object_key(part), part.sql(), undo)))
        .collect()
}

/// The key of the table or domain a part added later belongs to.
fn part_owner(object: &Creatable<'_>) -> Option<String> {
    match object {
        Creatable::ColumnDefault(table, _) | Creatable::TableConstraint(table, _) => {
            Some(format!("table {}", table.name))
        }
        Creatable::DomainConstraint(domain, _) | Creatable::DomainDefault(domain) => {
            Some(format!("domain {}", domain.name))
        }
        _ => None,
    }
}

fn object_key(object: &Creatable<'_>) -> String {
    match object {
        Creatable::Enum(item) => format!("enum {}", item.name),
        Creatable::Domain(item, _) => format!("domain {}", item.name),
        Creatable::Composite(item) => format!("type {}", item.name),
        Creatable::Sequence(item) => format!("sequence {}", item.name),
        Creatable::Function(item) => format!("function {}", item.signature()),
        Creatable::FunctionPlaceholder(item, ..) => format!("function placeholder {}", item.signature()),
        Creatable::Table(item, _) => format!("table {}", item.name),
        Creatable::View(item) => {
            format!("{} {}", if item.materialized { "materialized view" } else { "view" }, item.name)
        }
        Creatable::ColumnDefault(table, column) => {
            format!("column default {}.{}", table.name, quote::identifier(&column.name))
        }
        Creatable::TableConstraint(table, constraint) => {
            format!("constraint {}.{}", table.name, quote::identifier(&constraint.name))
        }
        Creatable::DomainConstraint(domain, constraint) => {
            format!("domain constraint {}.{}", domain.name, quote::identifier(&constraint.name))
        }
        Creatable::DomainDefault(domain) => format!("domain default {}", domain.name),
    }
}

/// What each dependency-ordered object needs, by key (for diffs).
pub(super) fn creation_dependencies(schema: &DatabaseSchema) -> BTreeMap<String, Vec<String>> {
    schema.creation_order().iter().map(|object| (object_key(object), object.depends_on().to_vec())).collect()
}

/// The keys of the dependency-ordered objects, in creation order (for diffs).
pub(super) fn creation_keys(schema: &DatabaseSchema) -> Vec<String> {
    schema.creation_order().iter().map(object_key).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_of_a_partitioned_table_covers_its_partitions_whatever_its_name_and_the_tables_spelling() {
        let table = QualifiedName::new("public", "merge_action");
        // PostgreSQL 17+ quote `merge_action` (a keyword there), 13-16 do not.
        for printed in ["public.\"merge_action\"", "public.merge_action"] {
            for name in ["plain", "\"x ON ONLY public.\"\"merge_action\"\" y\"", "\"x ON ONLY public.merge_action y\""]
            {
                let definition = format!("CREATE UNIQUE INDEX {name} ON ONLY {printed} USING btree (k)");
                assert_eq!(
                    create_index(Some(&table), &definition),
                    format!("CREATE UNIQUE INDEX {name} ON {printed} USING btree (k);"),
                );
            }
        }
        let plain = "CREATE INDEX i ON public.t USING btree (k)";
        assert_eq!(create_index(None, plain), format!("{plain};"));
    }

    #[test]
    fn a_placeholder_keeps_the_signature_and_returns_what_plpgsql_allows() {
        let mut schema = DatabaseSchema::default();
        schema.enums.push(super::super::EnumType {
            name: QualifiedName::new("public", "mood"),
            labels: vec!["it's fine".to_owned(), "sad".to_owned()],
        });
        let domain = |name: &str, checked: bool| super::super::Domain {
            name: QualifiedName::new("public", name),
            base_type: "integer".to_owned(),
            not_null: false,
            default: None,
            collation: None,
            constraints: if checked {
                vec![super::super::DomainConstraint {
                    name: "positive_check".to_owned(),
                    definition: "CHECK ((VALUE > 0))".to_owned(),
                }]
            } else {
                Vec::new()
            },
            depends_on: Vec::new(),
            own_depends_on: Vec::new(),
            constraints_depend_on: BTreeMap::new(),
            default_depends_on: Vec::new(),
        };
        let mut required = domain("required", false);
        required.not_null = true;
        schema.domains = vec![domain("plain", false), domain("positive", true), required];
        let function = |header: &str| super::super::Function {
            name: QualifiedName::new("public", "f"),
            arguments: String::new(),
            argument_types: String::new(),
            kind: RoutineKind::Function,
            definition: format!("{header}\n LANGUAGE sql\n IMMUTABLE\nBEGIN ATOMIC\n SELECT 1;\nEND\n"),
            depends_on: Vec::new(),
        };
        let placeholder = |schema: &DatabaseSchema, header: &str| {
            let function = function(header);
            Creatable::Function(&function).placeholder(schema).map(|placeholder| placeholder.sql())
        };
        assert_eq!(
            placeholder(&schema, "CREATE OR REPLACE FUNCTION public.f(x integer)\n RETURNS integer").unwrap(),
            "CREATE OR REPLACE FUNCTION public.f(x integer)\n RETURNS integer\n LANGUAGE plpgsql\n IMMUTABLE\nAS \
             $placeholder$BEGIN RETURN 1; END$placeholder$;"
        );
        for (result, body) in [
            ("numeric(10,2)", "RETURN 1;"),
            ("timestamp(3) with time zone", "RETURN 'epoch';"),
            ("character varying(20)", "RETURN '1';"),
            ("boolean", "RETURN false;"),
            ("public.mood", "RETURN 'it''s fine';"),
            ("inet", "RETURN '0.0.0.0';"),
            ("integer[]", "RETURN '{}';"),
            ("jsonb", "RETURN 'null';"),
            ("tstzrange", "RETURN 'empty';"),
            ("public.plain", "RETURN 1;"),
            ("public.required", "RETURN 1;"),
            ("public.positive", "RETURN NULL;"),
            ("point", "RETURN NULL;"),
            ("void", "RETURN;"),
            ("SETOF integer", "RETURN;"),
            ("TABLE(n integer)", "RETURN;"),
        ] {
            let sql =
                placeholder(&schema, &format!("CREATE OR REPLACE FUNCTION public.f()\n RETURNS {result}")).unwrap();
            assert!(sql.contains(&format!("$placeholder$BEGIN {body} END$placeholder$")), "{result}: {sql}");
        }
        for header in [
            "CREATE OR REPLACE FUNCTION public.f(x integer, OUT y integer)\n RETURNS integer",
            "CREATE OR REPLACE FUNCTION public.f(INOUT y integer)\n RETURNS integer",
        ] {
            let sql = placeholder(&schema, header).unwrap();
            assert!(sql.starts_with(header) && sql.contains("BEGIN RETURN; END"), "{sql}");
        }
        // A partition key calling it: null would fold `x + f()` into a
        // constant, so no placeholder without a known value.
        let mut table = Table {
            name: QualifiedName::new("public", "t"),
            unlogged: false,
            partition_key: Some("RANGE ((x + public.f()))".to_owned()),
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
        schema.tables.push(table.clone());
        assert_eq!(placeholder(&schema, "CREATE OR REPLACE FUNCTION public.f()\n RETURNS point"), None);
        assert!(placeholder(&schema, "CREATE OR REPLACE FUNCTION public.f()\n RETURNS integer").is_some());
        // A key may reach it through other functions: any partitioned table counts.
        table.partition_key = Some("RANGE ((x + public.g()))".to_owned());
        schema.tables = vec![table];
        assert_eq!(placeholder(&schema, "CREATE OR REPLACE FUNCTION public.f()\n RETURNS point"), None);
        schema.tables.clear();
        assert!(placeholder(&schema, "CREATE OR REPLACE FUNCTION public.f()\n RETURNS point").is_some());
    }

    #[test]
    fn the_name_in_a_key_is_its_last_part_without_quotes() {
        assert_eq!(need_name("table public.t"), "t");
        assert_eq!(need_name("materialized view app.\"Sales.Totals\""), "Sales.Totals");
        assert_eq!(need_name("function public.f(integer, text)"), "f");
        assert_eq!(need_name("enum \"My Schema\".mood"), "mood");
    }

    #[test]
    fn a_function_body_mentions_a_name_as_a_whole_word_in_any_case() {
        assert!(mentions_word("AS $function$SELECT sum(n) FROM public.zz$function$", "zz"));
        assert!(mentions_word("SELECT count(*) FROM ZZ", "zz"));
        assert!(mentions_word("SELECT 1 FROM \"Totals\"", "Totals"));
        assert!(!mentions_word("SELECT sum(n) FROM public.zz_old", "zz"));
        assert!(!mentions_word("SELECT 1", ""));
    }
}
