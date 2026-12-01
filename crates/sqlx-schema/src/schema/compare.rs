//! Comparing two schemas: every object becomes a key and a definition.

use std::collections::BTreeMap;
use std::fmt;

use super::quote;
use super::{DatabaseSchema, IdentityKind, NamedStatement, QualifiedName, SequenceOptions};

/// One object that differs between two schemas.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SchemaDifference {
    /// The object's key, e.g. `column public.person.email`.
    pub object: String,
    /// Its definition in the first schema (the one `compare` is called
    /// on), or `None` when it is missing there.
    pub left: Option<String>,
    /// Its definition in the second schema, or `None` when it is missing there.
    pub right: Option<String>,
}

impl fmt::Display for SchemaDifference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.left, &self.right) {
            (Some(left), Some(right)) => write!(formatter, "{}: `{left}` vs `{right}`", self.object),
            (Some(_), None) => write!(formatter, "{}: only in the first database", self.object),
            (None, Some(_)) => write!(formatter, "{}: only in the second database", self.object),
            (None, None) => write!(formatter, "{}", self.object),
        }
    }
}

/// Result of comparing two schemas.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SchemaComparison {
    /// Objects missing from one side or defined differently.
    pub differences: Vec<SchemaDifference>,
    /// Tables whose columns are the same but in a different order. Not a
    /// difference: shadow-column migrations legitimately reorder columns.
    pub column_order_warnings: Vec<String>,
}

impl SchemaComparison {
    /// Whether the schemas match; column order warnings do not count.
    pub fn is_identical(&self) -> bool {
        self.differences.is_empty()
    }

    /// The first few differences, for messages.
    pub fn summary(&self, limit: usize) -> String {
        // Object names come from the database: whoever can create objects
        // chooses them, terminal escapes included.
        let mut lines: Vec<String> = self
            .differences
            .iter()
            .take(limit)
            .map(|difference| crate::error::printable(&difference.to_string()))
            .collect();
        if self.differences.len() > limit {
            lines.push(format!("... and {} more", self.differences.len() - limit));
        }
        lines.join("; ")
    }
}

/// A long definition (a function's body) is compared by its hash, so
/// messages stay short.
fn short(definition: &str) -> String {
    if definition.len() <= 200 {
        return definition.to_owned();
    }
    use sha2::Digest;
    let digest = sha2::Sha256::digest(definition.as_bytes());
    let hex: String = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    format!("{}... (sha256 {hex})", definition.chars().take(60).collect::<String>())
}

fn sequence_options(data_type: &str, options: &SequenceOptions) -> String {
    format!(
        "{data_type} START {} INCREMENT {} MIN {} MAX {} CACHE {}{}",
        options.start,
        options.increment,
        options.min_value,
        options.max_value,
        options.cache,
        if options.cycle { " CYCLE" } else { "" }
    )
}

impl DatabaseSchema {
    /// Every object as a key (`column public.person.email`) and its
    /// definition, in key order.
    pub fn objects(&self) -> BTreeMap<String, String> {
        let mut objects = BTreeMap::new();
        let mut insert = |key: String, definition: String| {
            objects.insert(key, definition);
        };
        for schema in &self.schemas {
            insert(format!("schema {}", quote::identifier(schema)), String::new());
        }
        for extension in &self.extensions {
            insert(
                format!("extension {}", quote::identifier(&extension.name)),
                format!("schema {}", quote::identifier(&extension.schema)),
            );
        }
        for enumeration in &self.enums {
            // Quoted, so a label holding a comma is not two labels.
            let labels: Vec<String> = enumeration.labels.iter().map(|label| quote::literal(label)).collect();
            insert(format!("enum {}", enumeration.name), labels.join(", "));
        }
        for domain in &self.domains {
            insert(
                format!("domain {}", domain.name),
                format!(
                    "{}{}{}{}",
                    domain.base_type,
                    if domain.not_null { " NOT NULL" } else { "" },
                    domain.default.as_ref().map(|default| format!(" DEFAULT {default}")).unwrap_or_default(),
                    domain.collation.as_ref().map(|collation| format!(" COLLATE {collation}")).unwrap_or_default(),
                ),
            );
            for constraint in &domain.constraints {
                insert(
                    format!("domain constraint {}.{}", domain.name, quote::identifier(&constraint.name)),
                    constraint.definition.clone(),
                );
            }
        }
        for composite in &self.composite_types {
            let attributes: Vec<String> = composite
                .attributes
                .iter()
                .map(|attribute| {
                    // Quoted, so a name holding `, ` is not two attributes.
                    format!(
                        "{} {}{}",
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
            insert(format!("type {}", composite.name), attributes.join(", "));
        }
        for sequence in &self.sequences {
            let owner = sequence
                .owned_by
                .as_ref()
                .map(|owner| format!(" OWNED BY {}.{}", owner.table, quote::identifier(&owner.column)))
                .unwrap_or_default();
            insert(
                format!("sequence {}", sequence.name),
                format!("{}{owner}", sequence_options(&sequence.data_type, &sequence.options)),
            );
        }
        for function in &self.functions {
            insert(format!("function {}", function.signature()), short(&function.definition));
        }
        for table in &self.tables {
            insert_table_objects(table, &mut insert);
        }
        for view in &self.views {
            let kind = if view.materialized { "materialized view" } else { "view" };
            let options =
                if view.options.is_empty() { String::new() } else { format!(" WITH ({})", view.options.join(", ")) };
            // Whether a materialized view holds rows is data, not schema
            // (an application refreshes it): not compared.
            let identity = view
                .replica_identity
                .as_ref()
                .map(|identity| format!(" REPLICA IDENTITY {}", identity.clause()))
                .unwrap_or_default();
            insert(format!("{kind} {}", view.name), format!("{}{options}{identity}", view.definition));
            insert_statements("index", &view.name, &view.indexes, false, &mut insert);
            insert_statements("trigger", &view.name, &view.triggers, true, &mut insert);
        }
        for object in &self.unsupported {
            insert(format!("{} {}", object.kind, object.name), String::new());
        }
        objects
    }

    /// Compare with `other` (this schema is "first", `other` "second").
    pub fn compare(&self, other: &DatabaseSchema) -> SchemaComparison {
        let (mine, theirs) = (self.objects(), other.objects());
        let mut differences = Vec::new();
        for (object, definition) in &mine {
            match theirs.get(object) {
                Some(other_definition) if other_definition == definition => {}
                other_definition => differences.push(SchemaDifference {
                    object: object.clone(),
                    left: Some(definition.clone()),
                    right: other_definition.cloned(),
                }),
            }
        }
        for (object, definition) in &theirs {
            if !mine.contains_key(object) {
                differences.push(SchemaDifference {
                    object: object.clone(),
                    left: None,
                    right: Some(definition.clone()),
                });
            }
        }
        let column_order_warnings = self
            .tables
            .iter()
            .filter_map(|table| {
                let other_table = other.table(&table.name)?;
                let columns: Vec<&str> = table.columns.iter().map(|column| column.name.as_str()).collect();
                let other_columns: Vec<&str> = other_table.columns.iter().map(|column| column.name.as_str()).collect();
                let same_set =
                    columns.len() == other_columns.len() && columns.iter().all(|column| other_columns.contains(column));
                (same_set && columns != other_columns).then(|| {
                    format!("{}: column order {} vs {}", table.name, columns.join(","), other_columns.join(","))
                })
            })
            .collect();
        SchemaComparison { differences, column_order_warnings }
    }
}

/// Indexes are named in their schema (`index public.person_email`),
/// triggers in their table (`trigger public.person.audit`).
fn insert_statements(
    kind: &str,
    relation: &QualifiedName,
    statements: &[NamedStatement],
    in_relation: bool,
    insert: &mut impl FnMut(String, String),
) {
    for statement in statements {
        let key = if in_relation {
            format!("{kind} {relation}.{}", quote::identifier(&statement.name))
        } else {
            format!("{kind} {}", QualifiedName::new(relation.schema.clone(), statement.name.clone()))
        };
        let firing = statement.firing.map(|firing| format!(" {}", firing.clause())).unwrap_or_default();
        insert(key, format!("{}{firing}", statement.definition));
    }
}

fn insert_table_objects(table: &super::Table, insert: &mut impl FnMut(String, String)) {
    let mut definition = Vec::new();
    if table.unlogged {
        definition.push("UNLOGGED".to_owned());
    }
    if let Some(key) = &table.partition_key {
        definition.push(format!("PARTITION BY {key}"));
    }
    if let Some(partition) = &table.partition_of {
        definition.push(format!("PARTITION OF {} {}", partition.parent, partition.bound));
    }
    if !table.options.is_empty() {
        definition.push(format!("WITH ({})", table.options.join(", ")));
    }
    if let Some(identity) = &table.replica_identity {
        definition.push(format!("REPLICA IDENTITY {}", identity.clause()));
    }
    insert(format!("table {}", table.name), definition.join(" "));
    for column in &table.columns {
        let identity = column
            .identity
            .as_ref()
            .map(|identity| {
                let kind = match identity.kind {
                    IdentityKind::Always => "ALWAYS",
                    IdentityKind::ByDefault => "BY DEFAULT",
                };
                format!(" IDENTITY {kind} ({})", sequence_options(&column.data_type, &identity.options))
            })
            .unwrap_or_default();
        let generated = column
            .generated
            .as_ref()
            .map(|generated| format!(" GENERATED ({}) {:?}", generated.expression, generated.kind))
            .unwrap_or_default();
        insert(
            format!("column {}.{}", table.name, quote::identifier(&column.name)),
            format!(
                "{}{}{}{identity}{generated}{}",
                column.data_type,
                if column.not_null { " NOT NULL" } else { "" },
                column.default.as_ref().map(|default| format!(" DEFAULT {default}")).unwrap_or_default(),
                column.collation.as_ref().map(|collation| format!(" COLLATE {collation}")).unwrap_or_default(),
            ),
        );
    }
    for constraint in &table.constraints {
        insert(
            format!("constraint {}.{}", table.name, quote::identifier(&constraint.name)),
            constraint.definition.clone(),
        );
    }
    insert_statements("index", &table.name, &table.indexes, false, insert);
    insert_statements("trigger", &table.name, &table.triggers, true, insert);
    if let Some(security) = &table.row_security {
        insert(
            format!("row security {}", table.name),
            match (security.enabled, security.forced) {
                (true, true) => "enabled, forced",
                (true, false) => "enabled",
                (false, true) => "forced",
                (false, false) => "disabled",
            }
            .to_owned(),
        );
    }
    for policy in &table.policies {
        // Quoted, so a role named `a,b` is not two roles (`public` stands
        // for everyone, and no role can have that name).
        let roles: Vec<String> = policy.roles.iter().map(|role| quote::identifier(role)).collect();
        insert(
            format!("policy {}.{}", table.name, quote::identifier(&policy.name)),
            format!(
                "{} FOR {} TO {}{}{}",
                if policy.permissive { "PERMISSIVE" } else { "RESTRICTIVE" },
                policy.command,
                roles.join(", "),
                policy.using.as_ref().map(|using| format!(" USING ({using})")).unwrap_or_default(),
                policy.with_check.as_ref().map(|check| format!(" WITH CHECK ({check})")).unwrap_or_default(),
            ),
        );
    }
}
