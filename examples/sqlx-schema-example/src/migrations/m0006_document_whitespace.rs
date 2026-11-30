//! `0006_document_whitespace`: collapse repeated whitespace in document
//! bodies.
//!
//! `document` rows are sealed with `xmin`, and rewriting a body gives the row
//! a new `xmin`, so the migration re-seals every row it changes and declares
//! `document` in `tables_receiving_new_xmin`. It runs in the migration's single
//! transaction; `DocumentSeal::rewrite_body` writes the body and the seal
//! inside one savepoint, so both row versions share the savepoint's `xmin`,
//! which `RETURNING xmin` reports and the row keeps after commit.

use sqlx_schema::sqlx::{self, PgConnection};
use sqlx_schema::{Execution, MigrationCode, MigrationCodeResult, MigrationContext, async_trait};
use uuid::Uuid;

use crate::seal::DocumentSeal;

/// One transaction with [`DocumentWhitespace`] as its code; it re-seals the
/// documents it rewrites.
pub const EXECUTION: Execution = Execution {
    code: Some(|| Box::new(DocumentWhitespace)),
    tables_receiving_new_xmin: &["document"],
    ..Execution::DEFAULT
};

/// The code of `0006_document_whitespace`.
#[derive(Debug)]
pub struct DocumentWhitespace;

impl DocumentWhitespace {
    /// `body` with every run of whitespace replaced by one space.
    pub fn collapse_whitespace(body: &str) -> String {
        body.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

#[async_trait]
impl MigrationCode for DocumentWhitespace {
    async fn up(&self, connection: &mut PgConnection, _context: &MigrationContext) -> MigrationCodeResult {
        let documents: Vec<(Uuid, String)> =
            sqlx::query_as("SELECT rid, body FROM document").fetch_all(&mut *connection).await?;
        for (rid, body) in documents {
            let collapsed = Self::collapse_whitespace(&body);
            // Rows that do not change keep their xmin and their valid seal.
            if collapsed != body {
                DocumentSeal::rewrite_body(connection, rid, &collapsed).await?;
            }
        }
        Ok(())
    }
}
