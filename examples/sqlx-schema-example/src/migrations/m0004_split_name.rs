//! `0004_split_name`: split `person.full_name` into `first_name` and
//! `last_name`.
//!
//! * up.pre adds the new nullable columns.
//! * up code parses names in Rust, one transaction and checkpoint per batch.
//! * up.post makes the columns NOT NULL and drops `full_name`.
//! * up.abort drops the new columns; the code never touched `full_name`.
//! * down (single transaction) rebuilds `full_name`.
//!
//! Uses runtime `sqlx::query`, never `query!`: the compile-time macros check
//! against today's schema, not the schema as it was at this migration.

use sqlx_schema::sqlx::{self, Connection, PgConnection};
use sqlx_schema::{Execution, ExecutionMode, MigrationCode, MigrationCodeResult, MigrationContext, async_trait};
use uuid::Uuid;

/// Rows per batch transaction.
const BATCH_SIZE: i64 = 1000;

/// A person row as this migration sees it.
struct PersonName {
    rid: Uuid,
    full_name: String,
}

/// First and last name parsed from a full name.
#[derive(Debug, PartialEq, Eq)]
pub struct SplitPersonName {
    /// Everything before the last name (first and middle names).
    pub first_name: String,
    /// The last word, or the part before the comma; empty for a single word.
    pub last_name: String,
}

impl SplitPersonName {
    /// Parse "Last, First" or "First Middle Last".
    pub fn parse(full_name: &str) -> Self {
        let normalized = full_name.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Some((last_name, first_name)) = normalized.split_once(',') {
            return SplitPersonName {
                first_name: first_name.trim().to_owned(),
                last_name: last_name.trim().to_owned(),
            };
        }
        match normalized.rsplit_once(' ') {
            Some((first_name, last_name)) => {
                SplitPersonName { first_name: first_name.to_owned(), last_name: last_name.to_owned() }
            }
            None => SplitPersonName { first_name: normalized, last_name: String::new() },
        }
    }
}

/// Phased, resumable and abortable, with [`SplitName`] as its code.
pub const EXECUTION: Execution = Execution {
    up: ExecutionMode::Phased { resumable: true, abortable: true },
    code: Some(|| Box::new(SplitName)),
    ..Execution::DEFAULT
};

/// The code of `0004_split_name`.
#[derive(Debug)]
pub struct SplitName;

impl SplitName {
    async fn next_batch(connection: &mut PgConnection, after: Uuid) -> Result<Vec<PersonName>, sqlx::Error> {
        let rows: Vec<(Uuid, String)> =
            sqlx::query_as("SELECT rid, full_name FROM person WHERE rid > $1 ORDER BY rid LIMIT $2")
                .bind(after)
                .bind(BATCH_SIZE)
                .fetch_all(&mut *connection)
                .await?;
        Ok(rows.into_iter().map(|(rid, full_name)| PersonName { rid, full_name }).collect())
    }

    async fn write_batch(connection: &mut PgConnection, batch: &[PersonName]) -> Result<(), sqlx::Error> {
        let mut rids = Vec::with_capacity(batch.len());
        let mut first_names = Vec::with_capacity(batch.len());
        let mut last_names = Vec::with_capacity(batch.len());
        for person in batch {
            let split = SplitPersonName::parse(&person.full_name);
            rids.push(person.rid);
            first_names.push(split.first_name);
            last_names.push(split.last_name);
        }
        sqlx::query(
            "UPDATE person SET first_name = batch.first_name, last_name = batch.last_name
             FROM UNNEST($1::uuid[], $2::text[], $3::text[]) AS batch(rid, first_name, last_name)
             WHERE person.rid = batch.rid",
        )
        .bind(&rids)
        .bind(&first_names)
        .bind(&last_names)
        .execute(&mut *connection)
        .await?;
        Ok(())
    }
}

#[async_trait]
impl MigrationCode for SplitName {
    async fn up(&self, connection: &mut PgConnection, context: &MigrationContext) -> MigrationCodeResult {
        // Continue after the last batch that committed, if we were interrupted.
        let mut last_processed: Uuid = context.load_checkpoint(connection).await?.unwrap_or(Uuid::nil());
        loop {
            let mut transaction = connection.begin().await?;
            let batch = Self::next_batch(&mut transaction, last_processed).await?;
            let Some(last_in_batch) = batch.last() else { break };
            last_processed = last_in_batch.rid;
            Self::write_batch(&mut transaction, &batch).await?;
            // Same transaction as the batch: data and checkpoint commit together.
            context.save_checkpoint(&mut transaction, &last_processed).await?;
            transaction.commit().await?;
            context.batch_committed().await?;
        }
        Ok(())
    }

    async fn down(&self, connection: &mut PgConnection, _context: &MigrationContext) -> MigrationCodeResult {
        // Down runs in a single transaction: do not commit here.
        sqlx::query("UPDATE person SET full_name = trim(first_name || ' ' || last_name)")
            .execute(&mut *connection)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::SplitPersonName;

    #[test]
    fn parses_names() {
        assert_eq!(SplitPersonName::parse("Ada  Lovelace").last_name, "Lovelace");
        assert_eq!(SplitPersonName::parse("Lovelace, Ada").first_name, "Ada");
        assert_eq!(SplitPersonName::parse("Cher").last_name, "");
    }
}
