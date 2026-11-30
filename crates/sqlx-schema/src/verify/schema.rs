//! A comparable description of a database schema, read from the system
//! catalog (no `pg_dump` needed).
//!
//! Every object becomes a key (`column public.person.email`) and a
//! definition string. Two snapshots are equal when they have the same keys
//! and definitions. Column order is compared separately and reported as a
//! warning, because shadow columns legitimately produce a different order
//! than a fresh `CREATE TABLE`.
//!
//! Compared: schemas (also empty ones), tables (kind), columns (type, not
//! null, default, identity, generated, collation), table constraints,
//! indexes, views and materialized views (definition), sequences (type,
//! start, increment, cycle), enums (labels in order), domains (base type,
//! not null, default, collation) and their constraints, row-level security
//! (enabled, forced) and policies, functions and procedures (definition),
//! triggers and extensions (name).
//!
//! Not compared: privileges and ownership, comments, composite and range
//! types, partition bounds, table storage options and tablespaces, sequence
//! ownership (`OWNED BY`) and values, rules, statistics objects, event
//! triggers, publications and subscriptions, and extension versions. A
//! migration that differs only in these passes verification.

use std::collections::BTreeMap;
use std::fmt;

use sqlx::PgConnection;

use crate::state::{EVENT_LOG_TABLE, STATE_TABLE};

/// Schemas that belong to PostgreSQL itself.
const SYSTEM_SCHEMA_FILTER: &str = "n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%'";

/// A table, as `schema` and `name`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TableName {
    /// The schema (namespace), e.g. `public`.
    pub schema: String,
    /// The table name within the schema.
    pub name: String,
}

impl TableName {
    /// `"schema"."name"`, quoted for use in SQL.
    pub fn quoted(&self) -> String {
        let quote = |identifier: &str| format!("\"{}\"", identifier.replace('"', "\"\""));
        format!("{}.{}", quote(&self.schema), quote(&self.name))
    }
}

impl fmt::Display for TableName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}", self.schema, self.name)
    }
}

/// One object that differs between two snapshots.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SchemaDifference {
    /// The object's key, e.g. `column public.person.email`.
    pub object: String,
    /// Its definition in the first snapshot (the one `compare` is called
    /// on), or `None` when it is missing there.
    pub left: Option<String>,
    /// Its definition in the second snapshot, or `None` when it is missing there.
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

/// Result of comparing two snapshots.
#[derive(Clone, Debug, Default)]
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

/// The schema of one database.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SchemaSnapshot {
    objects: BTreeMap<String, String>,
    column_order: BTreeMap<TableName, Vec<String>>,
}

type ColumnRow = (String, String, String, String, bool, Option<String>, String, String, Option<String>);
/// schema, table, name, permissive, command, roles, using, with check
type PolicyRow = (String, String, String, String, String, String, Option<String>, Option<String>);
/// schema, name, base type, not null, default, collation
type DomainRow = (String, String, String, bool, Option<String>, Option<String>);

impl SchemaSnapshot {
    /// Read the schema, leaving out the migration bookkeeping tables.
    pub async fn capture(connection: &mut PgConnection) -> Result<Self, sqlx::Error> {
        let mut snapshot = SchemaSnapshot::default();
        snapshot.capture_schemas(connection).await?;
        snapshot.capture_relations(connection).await?;
        snapshot.capture_row_security(connection).await?;
        snapshot.capture_policies(connection).await?;
        snapshot.capture_domains(connection).await?;
        snapshot.capture_columns(connection).await?;
        snapshot.capture_constraints(connection).await?;
        snapshot.capture_indexes(connection).await?;
        snapshot.capture_views(connection).await?;
        snapshot.capture_sequences(connection).await?;
        snapshot.capture_enums(connection).await?;
        snapshot.capture_functions(connection).await?;
        snapshot.capture_triggers(connection).await?;
        snapshot.capture_extensions(connection).await?;
        Ok(snapshot)
    }

    /// The framework's own tables (in `public` only: an application table
    /// of the same name in another schema is compared like any other).
    fn is_bookkeeping(schema: &str, table: &str) -> bool {
        schema == "public" && (table == STATE_TABLE || table == EVENT_LOG_TABLE)
    }

    fn insert(&mut self, object: String, definition: String) {
        self.objects.insert(object, definition);
    }

    /// Every user schema, so that an empty one counts too.
    async fn capture_schemas(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!("SELECT n.nspname::text FROM pg_namespace n WHERE {SYSTEM_SCHEMA_FILTER}");
        let names: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(query)).fetch_all(&mut *connection).await?;
        for name in names {
            self.insert(format!("schema {name}"), String::new());
        }
        Ok(())
    }

    /// Tables with row-level security enabled (a separate key, so that
    /// [`SchemaSnapshot::tables`] still reads the kind from `table …`).
    async fn capture_row_security(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT n.nspname::text, c.relname::text, c.relforcerowsecurity FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE c.relrowsecurity AND {SYSTEM_SCHEMA_FILTER}"
        );
        let rows: Vec<(String, String, bool)> =
            sqlx::query_as(sqlx::AssertSqlSafe(query)).fetch_all(&mut *connection).await?;
        for (schema, table, forced) in rows {
            let definition = if forced { "enabled, forced" } else { "enabled" };
            self.insert(format!("row security {schema}.{table}"), definition.to_owned());
        }
        Ok(())
    }

    async fn capture_policies(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let rows: Vec<PolicyRow> = sqlx::query_as(
            "SELECT schemaname::text, tablename::text, policyname::text, permissive, cmd,
                        array_to_string(roles, ','), qual, with_check
                 FROM pg_policies",
        )
        .fetch_all(&mut *connection)
        .await?;
        for (schema, table, name, permissive, command, roles, using, with_check) in rows {
            let definition = format!(
                "{permissive} FOR {command} TO {roles}{}{}",
                using.map(|using| format!(" USING ({using})")).unwrap_or_default(),
                with_check.map(|check| format!(" WITH CHECK ({check})")).unwrap_or_default(),
            );
            self.insert(format!("policy {schema}.{table}.{name}"), definition);
        }
        Ok(())
    }

    /// Domains and their constraints (which have no table, so
    /// [`SchemaSnapshot::capture_constraints`] does not see them).
    async fn capture_domains(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT n.nspname::text, t.typname::text, format_type(t.typbasetype, t.typtypmod), t.typnotnull,
                    t.typdefault, CASE WHEN t.typcollation <> b.typcollation THEN co.collname::text END
             FROM pg_type t
             JOIN pg_namespace n ON n.oid = t.typnamespace
             JOIN pg_type b ON b.oid = t.typbasetype
             LEFT JOIN pg_collation co ON co.oid = t.typcollation
             WHERE t.typtype = 'd' AND {SYSTEM_SCHEMA_FILTER}"
        );
        let rows: Vec<DomainRow> = sqlx::query_as(sqlx::AssertSqlSafe(query)).fetch_all(&mut *connection).await?;
        for (schema, name, base_type, not_null, default, collation) in rows {
            let definition = format!(
                "{base_type}{}{}{}",
                if not_null { " NOT NULL" } else { "" },
                default.map(|default| format!(" DEFAULT {default}")).unwrap_or_default(),
                collation.map(|collation| format!(" COLLATE {collation}")).unwrap_or_default(),
            );
            self.insert(format!("domain {schema}.{name}"), definition);
        }
        let query = format!(
            "SELECT n.nspname::text, t.typname::text, con.conname::text, pg_get_constraintdef(con.oid)
             FROM pg_constraint con
             JOIN pg_type t ON t.oid = con.contypid
             JOIN pg_namespace n ON n.oid = t.typnamespace
             WHERE {SYSTEM_SCHEMA_FILTER}"
        );
        let rows: Vec<(String, String, String, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(query)).fetch_all(&mut *connection).await?;
        for (schema, domain, name, definition) in rows {
            self.insert(format!("domain constraint {schema}.{domain}.{name}"), definition);
        }
        Ok(())
    }

    async fn capture_relations(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT n.nspname::text, c.relname::text, c.relkind::text FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE c.relkind IN ('r', 'p', 'f') AND {SYSTEM_SCHEMA_FILTER}"
        );
        let rows: Vec<(String, String, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(query)).fetch_all(&mut *connection).await?;
        for (schema, name, kind) in rows.into_iter().filter(|row| !Self::is_bookkeeping(&row.0, &row.1)) {
            self.insert(format!("table {schema}.{name}"), kind);
        }
        Ok(())
    }

    async fn capture_columns(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT n.nspname::text, c.relname::text, a.attname::text, format_type(a.atttypid, a.atttypmod),
                    a.attnotnull, pg_get_expr(d.adbin, d.adrelid), a.attidentity::text, a.attgenerated::text,
                    CASE WHEN a.attcollation <> 0 AND a.attcollation <> t.typcollation THEN co.collname::text END
             FROM pg_attribute a
             JOIN pg_class c ON c.oid = a.attrelid
             JOIN pg_namespace n ON n.oid = c.relnamespace
             JOIN pg_type t ON t.oid = a.atttypid
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
             LEFT JOIN pg_collation co ON co.oid = a.attcollation
             WHERE c.relkind IN ('r', 'p', 'f', 'v', 'm') AND a.attnum > 0 AND NOT a.attisdropped AND {SYSTEM_SCHEMA_FILTER}
             ORDER BY n.nspname, c.relname, a.attnum"
        );
        let rows: Vec<ColumnRow> = sqlx::query_as(sqlx::AssertSqlSafe(query)).fetch_all(&mut *connection).await?;
        for (schema, table, column, data_type, not_null, default, identity, generated, collation) in rows {
            if Self::is_bookkeeping(&schema, &table) {
                continue;
            }
            let definition = format!(
                "{data_type}{}{}{}{}{}",
                if not_null { " NOT NULL" } else { "" },
                default.map(|default| format!(" DEFAULT {default}")).unwrap_or_default(),
                if identity.is_empty() { String::new() } else { format!(" IDENTITY({identity})") },
                if generated.is_empty() { String::new() } else { format!(" GENERATED({generated})") },
                collation.map(|collation| format!(" COLLATE {collation}")).unwrap_or_default(),
            );
            self.insert(format!("column {schema}.{table}.{column}"), definition);
            self.column_order.entry(TableName { schema, name: table }).or_default().push(column);
        }
        Ok(())
    }

    async fn capture_constraints(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT n.nspname::text, c.relname::text, con.conname::text, pg_get_constraintdef(con.oid)
             FROM pg_constraint con
             JOIN pg_class c ON c.oid = con.conrelid
             JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE {SYSTEM_SCHEMA_FILTER}"
        );
        let rows: Vec<(String, String, String, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(query)).fetch_all(&mut *connection).await?;
        for (schema, table, name, definition) in rows.into_iter().filter(|row| !Self::is_bookkeeping(&row.0, &row.1)) {
            self.insert(format!("constraint {schema}.{table}.{name}"), definition);
        }
        Ok(())
    }

    async fn capture_indexes(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let rows: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT schemaname::text, tablename::text, indexname::text, indexdef FROM pg_indexes
             WHERE schemaname NOT IN ('pg_catalog', 'information_schema')",
        )
        .fetch_all(&mut *connection)
        .await?;
        for (schema, _table, name, definition) in rows.into_iter().filter(|row| !Self::is_bookkeeping(&row.0, &row.1)) {
            self.insert(format!("index {schema}.{name}"), definition);
        }
        Ok(())
    }

    async fn capture_views(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT n.nspname::text, c.relname::text, c.relkind::text, pg_get_viewdef(c.oid)
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE c.relkind IN ('v', 'm') AND {SYSTEM_SCHEMA_FILTER}"
        );
        let rows: Vec<(String, String, String, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(query)).fetch_all(&mut *connection).await?;
        for (schema, name, kind, definition) in rows {
            let kind = if kind == "m" { "materialized view" } else { "view" };
            self.insert(format!("{kind} {schema}.{name}"), definition);
        }
        Ok(())
    }

    async fn capture_sequences(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let rows: Vec<(String, String, String, i64, i64, bool)> = sqlx::query_as(
            "SELECT schemaname::text, sequencename::text, data_type::text, increment_by, start_value, cycle FROM pg_sequences",
        )
        .fetch_all(&mut *connection)
        .await?;
        for (schema, name, data_type, increment, start, cycle) in rows {
            self.insert(
                format!("sequence {schema}.{name}"),
                format!("{data_type} START {start} INCREMENT {increment} CYCLE {cycle}"),
            );
        }
        Ok(())
    }

    async fn capture_enums(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT n.nspname::text, t.typname::text, string_agg(e.enumlabel::text, ',' ORDER BY e.enumsortorder)
             FROM pg_type t JOIN pg_enum e ON e.enumtypid = t.oid JOIN pg_namespace n ON n.oid = t.typnamespace
             GROUP BY n.nspname, t.typname",
        )
        .fetch_all(&mut *connection)
        .await?;
        for (schema, name, labels) in rows {
            self.insert(format!("enum {schema}.{name}"), labels);
        }
        Ok(())
    }

    async fn capture_functions(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT n.nspname::text, p.proname::text, pg_get_function_identity_arguments(p.oid), md5(pg_get_functiondef(p.oid))
             FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
             WHERE p.prokind IN ('f', 'p') AND {SYSTEM_SCHEMA_FILTER}
               AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.objid = p.oid AND d.deptype = 'e')"
        );
        let rows: Vec<(String, String, String, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(query)).fetch_all(&mut *connection).await?;
        for (schema, name, arguments, definition_hash) in rows {
            self.insert(format!("function {schema}.{name}({arguments})"), definition_hash);
        }
        Ok(())
    }

    async fn capture_triggers(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let query = format!(
            "SELECT n.nspname::text, c.relname::text, t.tgname::text, pg_get_triggerdef(t.oid)
             FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE NOT t.tgisinternal AND {SYSTEM_SCHEMA_FILTER}"
        );
        let rows: Vec<(String, String, String, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(query)).fetch_all(&mut *connection).await?;
        for (schema, table, name, definition) in rows {
            self.insert(format!("trigger {schema}.{table}.{name}"), definition);
        }
        Ok(())
    }

    async fn capture_extensions(&mut self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        let names: Vec<String> =
            sqlx::query_scalar("SELECT extname::text FROM pg_extension").fetch_all(&mut *connection).await?;
        for name in names {
            self.insert(format!("extension {name}"), String::new());
        }
        Ok(())
    }

    /// User tables (not views), for data comparison.
    pub fn tables(&self) -> Vec<TableName> {
        self.objects
            .iter()
            .filter_map(|(object, kind)| {
                let qualified = object.strip_prefix("table ")?;
                if kind != "r" && kind != "p" {
                    return None;
                }
                let (schema, name) = qualified.split_once('.')?;
                Some(TableName { schema: schema.to_owned(), name: name.to_owned() })
            })
            .collect()
    }

    /// Compare with `other` (this snapshot is "first", `other` "second").
    pub fn compare(&self, other: &SchemaSnapshot) -> SchemaComparison {
        let mut differences = Vec::new();
        for (object, definition) in &self.objects {
            match other.objects.get(object) {
                Some(other_definition) if other_definition == definition => {}
                other_definition => differences.push(SchemaDifference {
                    object: object.clone(),
                    left: Some(definition.clone()),
                    right: other_definition.cloned(),
                }),
            }
        }
        for (object, definition) in &other.objects {
            if !self.objects.contains_key(object) {
                differences.push(SchemaDifference {
                    object: object.clone(),
                    left: None,
                    right: Some(definition.clone()),
                });
            }
        }
        let column_order_warnings = self
            .column_order
            .iter()
            .filter_map(|(table, columns)| {
                let other_columns = other.column_order.get(table)?;
                let same_set =
                    columns.len() == other_columns.len() && columns.iter().all(|column| other_columns.contains(column));
                (same_set && columns != other_columns)
                    .then(|| format!("{table}: column order {} vs {}", columns.join(","), other_columns.join(",")))
            })
            .collect();
        SchemaComparison { differences, column_order_warnings }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_public_state_tables_are_skipped() {
        assert!(SchemaSnapshot::is_bookkeeping("public", "migration_state"));
        assert!(!SchemaSnapshot::is_bookkeeping("app", "migration_state"));
        assert!(!SchemaSnapshot::is_bookkeeping("public", "person"));
    }
}
