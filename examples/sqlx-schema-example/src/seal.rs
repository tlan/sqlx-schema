//! A small stand-in for `xmin`-based tamper detection.
//!
//! Each `document` row stores `seal = SHA-256(key, rid, xmin, body)`. Any
//! write outside the application gives the row a new `xmin`, which no longer
//! matches the seal. The application (and any migration that writes new row
//! versions) computes the seal from the row's actual `xmin`, read back with
//! `RETURNING xmin` in the same transaction and at the same transaction
//! level as the data write.

use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

/// Demonstration key; a real system keeps this secret outside the database.
const SEAL_KEY: &[u8] = b"example-seal-key";

/// Computes and checks document seals.
#[derive(Debug)]
pub struct DocumentSeal;

/// One version of a `document` row: what its seal covers.
struct DocumentVersion {
    rid: Uuid,
    /// The row version's `xmin`, as text.
    xmin: String,
    body: String,
}

impl DocumentVersion {
    /// SHA-256 over the key, the row's `rid` and `xmin`, and the body.
    fn seal(&self) -> Vec<u8> {
        let mut hasher = Sha256::new();
        hasher.update(SEAL_KEY);
        hasher.update(self.rid.as_bytes());
        hasher.update(self.xmin.as_bytes());
        hasher.update(self.body.as_bytes());
        hasher.finalize().to_vec()
    }

    /// Write the seal of this version. Must run in the transaction that
    /// wrote it, so the sealed row keeps the same `xmin`.
    async fn store_seal(&self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE document SET seal = $2 WHERE rid = $1")
            .bind(self.rid)
            .bind(self.seal())
            .execute(&mut *connection)
            .await?;
        Ok(())
    }
}

impl DocumentSeal {
    /// Insert a document and seal it.
    ///
    /// The insert and the seal update run in one transaction of their own
    /// (a savepoint when the caller already has a transaction), so both row
    /// versions get the same `xmin`. Two separate autocommitted statements
    /// would give the sealed row a different `xmin` than the one sealed.
    pub async fn insert(connection: &mut PgConnection, person_rid: Uuid, body: &str) -> Result<Uuid, sqlx::Error> {
        let mut transaction = connection.begin().await?;
        let (rid, xmin): (Uuid, String) = sqlx::query_as(
            "INSERT INTO document (person_rid, body, seal) VALUES ($1, $2, ''::bytea) RETURNING rid, xmin::text",
        )
        .bind(person_rid)
        .bind(body)
        .fetch_one(&mut *transaction)
        .await?;
        DocumentVersion { rid, xmin, body: body.to_owned() }.store_seal(&mut transaction).await?;
        transaction.commit().await?;
        Ok(rid)
    }

    /// Replace a document body and re-seal it, in one transaction of its own
    /// (see [`DocumentSeal::insert`]).
    pub async fn rewrite_body(connection: &mut PgConnection, rid: Uuid, body: &str) -> Result<(), sqlx::Error> {
        let mut transaction = connection.begin().await?;
        let xmin: String = sqlx::query_scalar("UPDATE document SET body = $2 WHERE rid = $1 RETURNING xmin::text")
            .bind(rid)
            .bind(body)
            .fetch_one(&mut *transaction)
            .await?;
        DocumentVersion { rid, xmin, body: body.to_owned() }.store_seal(&mut transaction).await?;
        transaction.commit().await
    }

    /// Number of documents whose seal does not match their current `xmin`.
    pub async fn count_broken_seals(connection: &mut PgConnection) -> Result<usize, sqlx::Error> {
        let rows: Vec<(Uuid, String, String, Vec<u8>)> =
            sqlx::query_as("SELECT rid, xmin::text, body, seal FROM document").fetch_all(&mut *connection).await?;
        Ok(rows
            .into_iter()
            .map(|(rid, xmin, body, seal)| (DocumentVersion { rid, xmin, body }, seal))
            .filter(|(version, seal)| version.seal() != *seal)
            .count())
    }
}
