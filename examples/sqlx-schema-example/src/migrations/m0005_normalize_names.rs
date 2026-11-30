//! `0005_normalize_names`: rewrite name casing in place ("aDA" -> "Ada")
//! and fill `display_name`.
//!
//! Rewriting in place loses the original values, so before each row is
//! changed its old values go into `migration_undo_r2_0002` in the same
//! transaction. That makes the migration abortable (the abort code restores rows
//! from the undo table in batches) and resumable (a re-run never overwrites
//! undo rows, thanks to `ON CONFLICT DO NOTHING`). The undo table is dropped
//! in up.post, the point of no return.

use sqlx_schema::sqlx::{self, Connection, PgConnection};
use sqlx_schema::{Execution, ExecutionMode, MigrationCode, MigrationCodeResult, MigrationContext, async_trait};
use uuid::Uuid;

const BATCH_SIZE: i64 = 1000;

/// A person's names as stored.
struct StoredName {
    rid: Uuid,
    first_name: String,
    last_name: String,
}

/// Title case for names: "aDA-mARIE" -> "Ada-Marie", "o'brien" -> "O'Brien".
pub fn title_case(name: &str) -> String {
    let mut result = String::with_capacity(name.len());
    let mut at_word_start = true;
    for character in name.chars() {
        if at_word_start {
            result.extend(character.to_uppercase());
        } else {
            result.extend(character.to_lowercase());
        }
        at_word_start = character.is_whitespace() || character == '-' || character == '\'';
    }
    result
}

/// Phased, resumable and abortable, with [`NormalizeNames`] as its code.
pub const EXECUTION: Execution = Execution {
    up: ExecutionMode::Phased { resumable: true, abortable: true },
    code: Some(|| Box::new(NormalizeNames)),
    ..Execution::DEFAULT
};

/// The code of `0005_normalize_names`.
#[derive(Debug)]
pub struct NormalizeNames;

impl NormalizeNames {
    async fn next_batch(connection: &mut PgConnection, after: Uuid) -> Result<Vec<StoredName>, sqlx::Error> {
        let rows: Vec<(Uuid, String, String)> =
            sqlx::query_as("SELECT rid, first_name, last_name FROM person WHERE rid > $1 ORDER BY rid LIMIT $2")
                .bind(after)
                .bind(BATCH_SIZE)
                .fetch_all(&mut *connection)
                .await?;
        Ok(rows.into_iter().map(|(rid, first_name, last_name)| StoredName { rid, first_name, last_name }).collect())
    }

    /// Save the original values; existing undo rows are kept, so a re-run
    /// after a crash never replaces originals with normalized values.
    async fn save_undo(connection: &mut PgConnection, rids: &[Uuid]) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO migration_undo_r2_0002 (rid, first_name, last_name)
             SELECT rid, first_name, last_name FROM person WHERE rid = ANY($1)
             ON CONFLICT (rid) DO NOTHING",
        )
        .bind(rids)
        .execute(&mut *connection)
        .await?;
        Ok(())
    }

    async fn write_normalized(connection: &mut PgConnection, batch: &[StoredName]) -> Result<(), sqlx::Error> {
        let rids: Vec<Uuid> = batch.iter().map(|name| name.rid).collect();
        let first_names: Vec<String> = batch.iter().map(|name| title_case(&name.first_name)).collect();
        let last_names: Vec<String> = batch.iter().map(|name| title_case(&name.last_name)).collect();
        let display_names: Vec<String> = first_names
            .iter()
            .zip(&last_names)
            .map(|(first_name, last_name)| format!("{first_name} {last_name}").trim().to_owned())
            .collect();
        sqlx::query(
            "UPDATE person SET first_name = batch.first_name, last_name = batch.last_name, display_name = batch.display_name
             FROM UNNEST($1::uuid[], $2::text[], $3::text[], $4::text[]) AS batch(rid, first_name, last_name, display_name)
             WHERE person.rid = batch.rid",
        )
        .bind(&rids)
        .bind(&first_names)
        .bind(&last_names)
        .bind(&display_names)
        .execute(&mut *connection)
        .await?;
        Ok(())
    }
}

#[async_trait]
impl MigrationCode for NormalizeNames {
    async fn up(&self, connection: &mut PgConnection, context: &MigrationContext) -> MigrationCodeResult {
        let mut last_processed: Uuid = context.load_checkpoint(connection).await?.unwrap_or(Uuid::nil());
        loop {
            let mut transaction = connection.begin().await?;
            let batch = Self::next_batch(&mut transaction, last_processed).await?;
            let Some(last_in_batch) = batch.last() else { break };
            last_processed = last_in_batch.rid;
            let rids: Vec<Uuid> = batch.iter().map(|name| name.rid).collect();
            Self::save_undo(&mut transaction, &rids).await?;
            Self::write_normalized(&mut transaction, &batch).await?;
            context.save_checkpoint(&mut transaction, &last_processed).await?;
            transaction.commit().await?;
            context.batch_committed().await?;
        }
        Ok(())
    }

    /// Restore original names from the undo table, deleting each restored
    /// undo row in the same transaction, so an interrupted abort can run again.
    async fn abort(&self, connection: &mut PgConnection, context: &MigrationContext) -> MigrationCodeResult {
        loop {
            let mut transaction = connection.begin().await?;
            let restored = sqlx::query(
                "WITH batch AS (
                     DELETE FROM migration_undo_r2_0002
                     WHERE rid IN (SELECT rid FROM migration_undo_r2_0002 ORDER BY rid LIMIT $1)
                     RETURNING rid, first_name, last_name
                 )
                 UPDATE person SET first_name = batch.first_name, last_name = batch.last_name
                 FROM batch WHERE person.rid = batch.rid",
            )
            .bind(BATCH_SIZE)
            .execute(&mut *transaction)
            .await?;
            transaction.commit().await?;
            if restored.rows_affected() == 0 {
                break;
            }
            context.batch_committed().await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::title_case;

    #[test]
    fn title_cases_names() {
        assert_eq!(title_case("aDA-mARIE"), "Ada-Marie");
        assert_eq!(title_case("o'brien"), "O'Brien");
        assert_eq!(title_case("ØSTBY"), "Østby");
    }
}
