//! Generating a migration from a database changed by hand.
//!
//! The desired schema comes from a database the user names (a development
//! database changed by hand, say). [`MigrationGeneration::prepare`] builds
//! the development migrations on a scratch database and diffs their schema
//! with it ([`SchemaDiff`]); a dropped column and an added one of the same
//! type may be a rename, which the diff asks about
//! ([`MigrationGeneration::rename_questions`]) instead of guessing.
//! [`MigrationGeneration::write`] generates the up and down SQL with the
//! answers, runs both on a fresh build to check them, and writes them as a
//! new development migration to review, as numbered files that commit one
//! after another (see [`SchemaDiffResult::up`]): labels added to enums
//! first, as PostgreSQL cannot use a label in the transaction that adds it;
//! new indexes on existing tables built concurrently; constraints added
//! `NOT VALID` and validated after. What the diff leaves to a person
//! is listed in the report and at the end of the up SQL.

use std::fmt;

use sqlx_schema_layout::MigrationsLayout;

use crate::catalog::MigrationCatalog;
use crate::development_migration::{self, SqlMigration};
use crate::error::Error;
use crate::schema::{DatabaseSchema, RenameQuestion, SchemaDiff, SchemaDiffOptions, SchemaDiffResult};
use crate::verify::{GeneratedSql, GenerationTarget, VerificationReport, Verifier};

/// What [`MigrationGeneration::write`] did.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct GeneratedMigration {
    /// The new migration's id; `None` when the schemas are the same.
    pub migration: Option<String>,
    /// The files written, relative to the crate.
    pub files: Vec<String>,
    /// The generated SQL and what is left to a person.
    pub diff: SchemaDiffResult,
    /// Running the SQL on a fresh build of the development migrations.
    pub check: Option<VerificationReport>,
}

impl fmt::Display for GeneratedMigration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(formatter, "{}", self.diff.to_string().trim_end())?;
        if let Some(check) = &self.check {
            writeln!(formatter, "{}", crate::error::printable(&check.to_string()))?;
        }
        match &self.migration {
            None => write!(formatter, "nothing was written"),
            Some(_) => write!(
                formatter,
                "wrote {}; review it (and write what is left by hand), rebuild and run `verify`",
                self.files.join(", ")
            ),
        }
    }
}

/// A migration being generated: the development migrations' schema and
/// the desired one.
#[derive(Debug)]
pub struct MigrationGeneration {
    diff: SchemaDiff,
    /// In scope, without what an empty scratch database has.
    desired: DatabaseSchema,
    /// What an empty scratch database has.
    empty: DatabaseSchema,
}

impl MigrationGeneration {
    /// Build the development migrations of `catalog` on `verifier`'s
    /// scratch server and prepare the diff to `desired` (the schema of the
    /// database the user changed). Refuses when the migration set on disk
    /// is not the one `catalog` was built from: the new migration would
    /// build on the wrong schema.
    pub async fn prepare(
        verifier: &Verifier,
        catalog: &MigrationCatalog,
        layout: &MigrationsLayout,
        desired: DatabaseSchema,
    ) -> Result<Self, Error> {
        let tree = catalog.tree();
        crate::source_check::ensure_source_matches(
            catalog,
            layout,
            tree.release(tree.development()).migrations.clone(),
        )?;
        let (current, report) = verifier.release_schema(tree.development()).await?;
        let Some(current) = current else {
            let failures: Vec<String> =
                report.failures().map(|check| format!("{}: {:?}", check.name, check.outcome)).collect();
            return Err(Error::Verification(format!(
                "the development migrations could not be built: {}",
                failures.join("; ")
            )));
        };
        // Only the schemas the set manages, without what every scratch
        // database has anyway (its setup, its template).
        let empty = verifier.empty_schema().await?;
        let current = development_migration::in_scope(layout, &current)?.without(&empty);
        let desired = development_migration::in_scope(layout, &desired)?.without(&empty);
        Ok(MigrationGeneration { diff: SchemaDiff::new(current, desired.clone()), desired, empty })
    }

    /// Lets the migration rewrite a table PostgreSQL cannot change in place
    /// for an enum rebuild ([`SchemaDiff::allow_table_rewrite`]).
    #[must_use]
    pub fn allow_table_rewrite(mut self) -> Self {
        self.diff = self.diff.allow_table_rewrite();
        self
    }

    /// Dropped columns and tables that may have been renamed; answer them in
    /// [`SchemaDiffOptions`].
    pub fn rename_questions(&self) -> Vec<RenameQuestion> {
        self.diff.rename_questions()
    }

    /// Generate the migration with `options`' answers, check it on a fresh
    /// build, and write it as development migration `description` (e.g.
    /// `add_phone`). Nothing is written when the schemas are the same, or
    /// when the generated SQL fails or does not do what the diff says.
    pub async fn write(
        self,
        verifier: &Verifier,
        catalog: &MigrationCatalog,
        layout: &MigrationsLayout,
        description: &str,
        options: &SchemaDiffOptions,
    ) -> Result<GeneratedMigration, Error> {
        let diff = self.diff.generate(options)?;
        if diff.is_empty() {
            return Ok(GeneratedMigration { migration: None, files: Vec::new(), diff, check: None });
        }
        let development = catalog.tree().development();
        let scope = development_migration::scope(layout)?;
        let check = verifier
            .check_generated_migration(
                development,
                &GeneratedSql {
                    up: &diff.up,
                    down: &diff.down,
                    left_by_hand: !diff.manual.is_empty(),
                    down_left_by_hand: !diff.down_manual.is_empty(),
                },
                &GenerationTarget { desired: &self.desired, scope: &scope, empty: &self.empty },
            )
            .await?;
        if check.has_failures() {
            return Err(Error::Verification(format!(
                "the generated migration does not pass its checks; nothing was written:\n{}",
                crate::error::printable(&check.report.to_string())
            )));
        }
        let header = "-- Generated by `sqlx-schema generate` from a database's schema; review it before use.\n\n";
        let headed = |files: &[String]| -> Vec<String> { files.iter().map(|file| format!("{header}{file}")).collect() };
        let (up, down) = (headed(&diff.up), headed(&diff.down));
        let (migration, files) =
            development_migration::write(catalog, layout, &SqlMigration { description, up: &up, down: &down })?;
        Ok(GeneratedMigration { migration: Some(migration), files, diff, check: Some(check.report) })
    }
}
