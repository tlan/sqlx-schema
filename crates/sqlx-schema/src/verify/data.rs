//! Data comparison and the `xmin` guard.

use std::collections::BTreeMap;

use sqlx::{AssertSqlSafe, PgConnection};

use crate::verify::schema::TableName;

/// One table whose rows differ between two databases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataDifference {
    /// The table, as `schema.name`.
    pub table: String,
    /// Row counts on each side and an example of a differing row.
    pub description: String,
}

/// The rows of every user table, as sorted JSON text. Comparing rows as
/// `jsonb` makes the comparison independent of column order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DataSnapshot {
    rows_by_table: BTreeMap<String, Vec<String>>,
}

impl DataSnapshot {
    /// Read the rows of `tables`, leaving out `excluded_columns`
    /// (`(table, column)` pairs, matched on the table name).
    pub async fn capture(
        connection: &mut PgConnection,
        tables: &[TableName],
        excluded_columns: &[(&str, &str)],
    ) -> Result<Self, sqlx::Error> {
        let mut rows_by_table = BTreeMap::new();
        for table in tables {
            let excluded: Vec<String> = excluded_columns
                .iter()
                .filter(|(excluded_table, _)| *excluded_table == table.name || *excluded_table == table.to_string())
                .map(|(_, column)| (*column).to_owned())
                .collect();
            let query = format!("SELECT (to_jsonb(row_value) - $1::text[])::text FROM {} AS row_value", table.quoted());
            let mut rows: Vec<String> =
                sqlx::query_scalar(AssertSqlSafe(query)).bind(&excluded).fetch_all(&mut *connection).await?;
            // Sorted here, not with ORDER BY: `compare` binary-searches in
            // Rust's (byte) order, which the database's collation may not
            // follow.
            rows.sort_unstable();
            rows_by_table.insert(table.to_string(), rows);
        }
        Ok(DataSnapshot { rows_by_table })
    }

    /// Tables whose rows differ, with a short description of each.
    pub fn compare(&self, other: &DataSnapshot) -> Vec<DataDifference> {
        let mut differences = Vec::new();
        let tables: std::collections::BTreeSet<&String> =
            self.rows_by_table.keys().chain(other.rows_by_table.keys()).collect();
        for table in tables {
            let empty = Vec::new();
            let first = self.rows_by_table.get(table).unwrap_or(&empty);
            let second = other.rows_by_table.get(table).unwrap_or(&empty);
            if first == second {
                continue;
            }
            let only_first: Vec<&String> = first.iter().filter(|row| second.binary_search(row).is_err()).collect();
            let only_second: Vec<&String> = second.iter().filter(|row| first.binary_search(row).is_err()).collect();
            let example = only_first.first().or(only_second.first()).map(|row| shorten(row, 200)).unwrap_or_default();
            differences.push(DataDifference {
                table: table.clone(),
                description: format!(
                    "{} rows vs {} rows; {} only in the first, {} only in the second; e.g. {example}",
                    first.len(),
                    second.len(),
                    only_first.len(),
                    only_second.len()
                ),
            });
        }
        differences
    }
}

fn shorten(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let shortened: String = text.chars().take(limit).collect();
    format!("{shortened}…")
}

/// The `xmin` values of sealed tables, to find migrations that write new row
/// versions without declaring it.
#[derive(Clone, Debug, Default)]
pub struct XminSnapshot {
    /// table -> (xmin -> number of rows with that xmin)
    counts_by_table: BTreeMap<String, BTreeMap<String, usize>>,
}

impl XminSnapshot {
    /// Read `xmin` of every row in `tables` (plain or `schema.table` names,
    /// read like SQL: unquoted parts fold to lower case, `"Quoted"` parts
    /// keep theirs; tables that do not exist yet are skipped).
    pub async fn capture(connection: &mut PgConnection, tables: &[&str]) -> Result<Self, sqlx::Error> {
        let mut counts_by_table = BTreeMap::new();
        for table in tables {
            // The text of a regclass is the relation's name quoted as needed
            // (and schema-qualified when not on the search path), so the
            // table read is exactly the one found.
            let relation: Option<String> =
                sqlx::query_scalar("SELECT to_regclass($1)::text").bind(*table).fetch_one(&mut *connection).await?;
            let Some(relation) = relation else { continue };
            let values: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!("SELECT xmin::text FROM {relation}")))
                .fetch_all(&mut *connection)
                .await?;
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for value in values {
                *counts.entry(value).or_default() += 1;
            }
            counts_by_table.insert((*table).to_owned(), counts);
        }
        Ok(XminSnapshot { counts_by_table })
    }

    /// Tables that have rows with an `xmin` not present before, i.e. new row
    /// versions written between the two snapshots.
    pub fn tables_with_new_row_versions(&self, after: &XminSnapshot) -> Vec<String> {
        let empty = BTreeMap::new();
        after
            .counts_by_table
            .iter()
            .filter(|(table, after_counts)| {
                let before_counts = self.counts_by_table.get(*table).unwrap_or(&empty);
                after_counts.iter().any(|(xmin, count)| before_counts.get(xmin).copied().unwrap_or(0) < *count)
            })
            .map(|(table, _)| table.clone())
            .collect()
    }
}
