//! Example application migrations built on `sqlx_schema`.
//!
//! The release tree (`migrations/releases.toml`) mirrors a real branching
//! history:
//!
//! ```text
//! R1 ── R1p1 ── R1p2 ─┬── R1p3                      (patch released after R2)
//!                     └── R2 ── R2p1 ── R3 ── development
//! ```
//!
//! `r1p3_0001_lowercase_email` is a fix released on the R1 line after R2;
//! `r2p1_0001_lowercase_email` is the same fix forward-ported to the R2
//! line, linked with `[[satisfies]]` so a database coming from R1p3 never
//! runs it twice.

pub mod migrations;
pub mod seal;

use std::sync::{Arc, OnceLock};

use sqlx_schema::sqlx::{self, PgConnection};
use sqlx_schema::verify::{DatabaseState, VerificationHooks};
use sqlx_schema::{
    CatalogDefinition, EmbeddedMigrations, ExecutionMode, MigrationCatalog, MigrationCodeResult, MigrationDefinition,
    ReleaseName, async_trait,
};
use uuid::Uuid;

use crate::migrations::document_whitespace::DocumentWhitespace;
use crate::migrations::normalize_names::NormalizeNames;
use crate::migrations::split_name::SplitName;
use crate::seal::DocumentSeal;

/// Every migration directory under `migrations/` and the release tree from
/// `migrations/releases.toml`, embedded at compile time.
pub static EMBEDDED_MIGRATIONS: EmbeddedMigrations = sqlx_schema::embed_migrations!("migrations");

/// Migrations that differ from the defaults (single transaction, no code).
pub static MIGRATION_DEFINITIONS: &[MigrationDefinition] = &[
    MigrationDefinition {
        up: ExecutionMode::Phased { resumable: true, abortable: true },
        code: Some(|| Box::new(SplitName)),
        ..MigrationDefinition::defaults("r2_0001_split_name")
    },
    MigrationDefinition {
        up: ExecutionMode::Phased { resumable: true, abortable: true },
        code: Some(|| Box::new(NormalizeNames)),
        ..MigrationDefinition::defaults("r2_0002_normalize_names")
    },
    MigrationDefinition {
        code: Some(|| Box::new(DocumentWhitespace)),
        tables_receiving_new_xmin: &["document"],
        ..MigrationDefinition::defaults("r2_0003_document_whitespace")
    },
];

/// Everything the example declares; [`catalog`] validates it.
pub const CATALOG_DEFINITION: CatalogDefinition =
    CatalogDefinition { embedded: EMBEDDED_MIGRATIONS, migration_definitions: MIGRATION_DEFINITIONS };

/// The validated catalog, built once.
///
/// # Panics
/// Panics when the catalog is invalid; `cargo test` catches that first.
pub fn catalog() -> Arc<MigrationCatalog> {
    static CATALOG: OnceLock<Arc<MigrationCatalog>> = OnceLock::new();
    CATALOG
        .get_or_init(|| Arc::new(MigrationCatalog::build(CATALOG_DEFINITION).unwrap_or_else(|error| panic!("{error}"))))
        .clone()
}

/// Number of persons the R1 seed inserts: enough for several batches.
pub const SEEDED_PERSONS: i64 = 2500;
/// Number of sealed documents the R1 seed inserts.
pub const SEEDED_DOCUMENTS: i64 = 60;

const FIRST_NAMES: [&str; 4] = ["aDA", "grace", "LINUS", "barbara"];
const LAST_NAMES: [&str; 4] = ["lovelace", "HOPPER", "torvalds", "liskov"];

/// Seed data and checks for the example schema.
pub struct ExampleVerificationHooks;

impl ExampleVerificationHooks {
    /// Persons with deliberately messy names, and sealed documents with
    /// repeated whitespace.
    async fn seed_release_1(connection: &mut PgConnection) -> MigrationCodeResult {
        let names: Vec<String> = (0..SEEDED_PERSONS as usize)
            .map(|index| {
                let (first, last) = (FIRST_NAMES[index % 4], LAST_NAMES[index % 4]);
                match index % 3 {
                    0 => format!("{first}  {last}"),
                    1 => format!("{last}, {first}"),
                    _ => format!("{first} {last}"),
                }
            })
            .collect();
        sqlx::query("INSERT INTO person (full_name) SELECT unnest($1::text[])")
            .bind(&names)
            .execute(&mut *connection)
            .await?;

        let person_rids: Vec<Uuid> = sqlx::query_scalar("SELECT rid FROM person ORDER BY rid LIMIT $1")
            .bind(SEEDED_DOCUMENTS)
            .fetch_all(&mut *connection)
            .await?;
        for (index, person_rid) in person_rids.into_iter().enumerate() {
            DocumentSeal::insert(connection, person_rid, &format!("Document  {index}   with   spacing")).await?;
        }
        Ok(())
    }

    /// Mixed-case emails, so the lowercase fix has work to do.
    async fn seed_release_1_patch_1(connection: &mut PgConnection) -> MigrationCodeResult {
        sqlx::query(
            "UPDATE person SET email = 'Person.' || numbered.position || '@Example.COM'
             FROM (SELECT rid, row_number() OVER (ORDER BY rid) AS position FROM person) AS numbered
             WHERE person.rid = numbered.rid",
        )
        .execute(&mut *connection)
        .await?;
        Ok(())
    }

    async fn count(connection: &mut PgConnection, query: &'static str) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(query).fetch_one(&mut *connection).await
    }
}

#[async_trait]
impl VerificationHooks for ExampleVerificationHooks {
    async fn seed(&self, connection: &mut PgConnection, release: ReleaseName) -> MigrationCodeResult {
        match release.as_str() {
            "R1" => Self::seed_release_1(connection).await,
            "R1p1" => Self::seed_release_1_patch_1(connection).await,
            _ => Ok(()),
        }
    }

    async fn check_invariants(&self, connection: &mut PgConnection, state: &DatabaseState) -> MigrationCodeResult {
        let lowercase_fix_applied =
            state.has_migration("r1p3_0001_lowercase_email") || state.has_migration("r2p1_0001_lowercase_email");
        if lowercase_fix_applied {
            let uppercase = Self::count(connection, "SELECT count(*) FROM person WHERE email <> lower(email)").await?;
            if uppercase > 0 {
                return Err(format!("{uppercase} emails are not lowercase after the lowercase fix").into());
            }
        }
        if state.has_migration("r2_0002_normalize_names") {
            let wrong = Self::count(
                connection,
                "SELECT count(*) FROM person WHERE display_name <> trim(first_name || ' ' || last_name)",
            )
            .await?;
            if wrong > 0 {
                return Err(format!("{wrong} persons have a display name that does not match their names").into());
            }
        }
        if state.has_migration("r2_0003_document_whitespace") {
            let unspaced = Self::count(connection, "SELECT count(*) FROM document WHERE body LIKE '%  %'").await?;
            if unspaced > 0 {
                return Err(format!("{unspaced} documents still contain repeated spaces").into());
            }
        }
        Ok(())
    }

    async fn verify_seals(&self, connection: &mut PgConnection, _state: &DatabaseState) -> MigrationCodeResult {
        let table_exists: bool =
            sqlx::query_scalar("SELECT to_regclass('document') IS NOT NULL").fetch_one(&mut *connection).await?;
        if !table_exists {
            return Ok(());
        }
        let broken = DocumentSeal::count_broken_seals(connection).await?;
        if broken > 0 {
            return Err(format!("{broken} documents have a seal that does not match their xmin").into());
        }
        Ok(())
    }

    fn sealed_tables(&self) -> &'static [&'static str] {
        &["document"]
    }

    /// Seals depend on `xmin`, which differs between any two upgrade paths;
    /// their validity is checked by `verify_seals` instead.
    fn columns_excluded_from_data_comparison(&self) -> &'static [(&'static str, &'static str)] {
        &[("document", "seal")]
    }
}

#[cfg(test)]
mod tests {
    use sqlx_schema::ReachabilityReport;

    #[test]
    fn catalog_is_valid_and_no_release_is_stranded() {
        let catalog = super::catalog();
        let report = ReachabilityReport::compute(&catalog);
        assert!(!report.has_errors(), "{:?}", report.stranded_releases);
    }
}
