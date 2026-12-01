//! Adopting a database that has no migrations: its schema becomes the
//! first migration of a new migration set.
//!
//! [`SchemaAdoption::adopt`] reads the schema of the database the user
//! names, renders it as SQL (without what every new database already has),
//! builds that SQL on a scratch database and compares the result with the
//! source, and only then writes it as one development migration (`up.pre.sql`
//! only: a baseline is not undone). Then `release cut` builds it from
//! scratch and records the release with its expected schema, and `stamp`
//! records each existing database as being at that release after comparing
//! its schema. A rendering mistake is therefore caught before anything is
//! recorded. Reference data is not part of a schema; add it by hand.

use std::fmt;

use sqlx_schema_layout::MigrationsLayout;

use crate::catalog::MigrationCatalog;
use crate::development_migration::{self, SqlMigration};
use crate::error::Error;
use crate::schema::DatabaseSchema;
use crate::verify::Verifier;

/// What [`SchemaAdoption::adopt`] wrote.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct AdoptedSchema {
    /// The new migration's id.
    pub migration: String,
    /// The files written, relative to the crate.
    pub files: Vec<String>,
    /// How many statements the baseline has.
    pub statements: usize,
    /// Objects the schema model cannot describe: listed in the baseline as
    /// work left to do by hand.
    pub not_rendered: Vec<String>,
    /// Column order differences between the source and the built baseline
    /// (not a difference: the baseline lists columns in table order).
    pub warnings: Vec<String>,
}

impl fmt::Display for AdoptedSchema {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            formatter,
            "wrote {} ({} statements), checked on a scratch database: it builds the source's schema",
            self.files.join(", "),
            self.statements
        )?;
        for warning in &self.warnings {
            writeln!(formatter, "warning: {}", crate::error::printable(warning))?;
        }
        if !self.not_rendered.is_empty() {
            writeln!(formatter, "left to do by hand (the schema model cannot describe them; listed in the file):")?;
            for object in &self.not_rendered {
                writeln!(formatter, "  - {}", crate::error::printable(object))?;
            }
            writeln!(formatter, "until the baseline creates them, `stamp` finds the schemas different")?;
        }
        write!(
            formatter,
            "next: review it (add reference data), rebuild, `release cut <name>`, then \
             `stamp --as <name>` on each existing database"
        )
    }
}

/// Adopting one database.
#[derive(Debug)]
pub struct SchemaAdoption;

/// Number of statements in rendered SQL (each ends with `;` at a line end).
fn statement_count(sql: &str) -> usize {
    sql.matches(";\n").count()
}

impl SchemaAdoption {
    /// Write `source` (the schema of the database being adopted) as the
    /// first migration, `description` (e.g. `baseline`), of the migration
    /// set in `layout`, which must have no migrations yet. `verifier`'s
    /// scratch server shows what every new database has and checks the
    /// SQL. Nothing is written when the SQL fails or builds another schema.
    pub async fn adopt(
        verifier: &Verifier,
        catalog: &MigrationCatalog,
        layout: &MigrationsLayout,
        source: &DatabaseSchema,
        description: &str,
    ) -> Result<AdoptedSchema, Error> {
        if !catalog.migrations().is_empty() {
            return Err(Error::refused(
                "adopting a database starts a migration set, and this one already has migrations",
            ));
        }
        let source = &development_migration::in_scope(layout, source)?;
        if source.is_empty() {
            return Err(Error::refused("the database has no schema objects to adopt"));
        }
        let empty = verifier.empty_schema().await?;
        let source = &source.without(&empty);
        let rendered = source.render_sql().map_err(|cycle| Error::refused(cycle.to_string()))?;
        let built = verifier.schema_built_by(&rendered.sql).await?.map_err(|message| {
            Error::Verification(format!(
                "the baseline SQL fails on a scratch database ({message}); nothing was written"
            ))
        })?;
        // What the scratch database has anyway (its setup, its template)
        // is not part of the comparison either.
        let built = development_migration::in_scope(layout, &built)?.without(&empty);
        let comparison = source.compare(&built);
        let unexpected: Vec<String> = comparison
            .differences
            .iter()
            .filter(|difference| !rendered.not_rendered.contains(&difference.object))
            .map(ToString::to_string)
            .collect();
        if !unexpected.is_empty() {
            return Err(Error::Verification(format!(
                "the baseline SQL builds another schema than the source's (source first): {}; nothing was written",
                crate::error::printable(&unexpected.join("; "))
            )));
        }
        let mut up = String::from(
            "-- The schema of an existing database, adopted by `sqlx-schema adopt`.\n\
             -- Reference data is not part of it: add what new databases need.\n",
        );
        if !rendered.not_rendered.is_empty() {
            up.push_str("-- Left to do by hand (the schema model cannot describe them):\n");
            for object in &rendered.not_rendered {
                up.push_str(&format!("--   {}\n", crate::error::printable(object).replace('\n', " ")));
            }
        }
        up.push('\n');
        up.push_str(&rendered.sql);
        let (migration, files) =
            development_migration::write(catalog, layout, &SqlMigration { description, up: &[up], down: &[] })?;
        Ok(AdoptedSchema {
            migration,
            files,
            statements: statement_count(&rendered.sql),
            not_rendered: rendered.not_rendered,
            warnings: comparison.column_order_warnings,
        })
    }
}
