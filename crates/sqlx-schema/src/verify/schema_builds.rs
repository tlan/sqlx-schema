//! Schema builds on scratch databases for adopting databases and generating
//! migrations: what an empty database has, what SQL builds, what a release
//! builds, and whether a generated migration does what it should.

use sqlx::{AssertSqlSafe, Connection, PgConnection};

use super::scratch_server::ScratchDatabase;
use super::{CheckOutcome, ReleaseTemplates, TemplateExtras, VerificationReport, VerificationRun, Verifier};
use crate::error::Error;
use crate::release::ReleaseName;
use crate::schema::{DatabaseSchema, SchemaComparison, SchemaDiff, SchemaDiffOptions};

/// Run `sql` in one transaction; the database's error as text when it fails.
async fn run_in_transaction(connection: &mut PgConnection, sql: &str) -> Result<Result<(), String>, Error> {
    let mut transaction = connection.begin().await?;
    match sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).execute(&mut *transaction).await {
        Ok(_) => {
            transaction.commit().await?;
            Ok(Ok(()))
        }
        Err(error) => {
            let _ = transaction.rollback().await;
            Ok(Err(error.to_string()))
        }
    }
}

/// Run `files` as a migration does: each in a transaction of its own, a
/// statement PostgreSQL refuses in one without; the database's error as
/// text when one fails.
async fn run_files(connection: &mut PgConnection, files: &[String]) -> Result<Result<(), String>, Error> {
    for sql in files {
        match crate::sql_text::outside_transaction(sql) {
            Ok(Some(_)) => {
                if let Err(error) = sqlx::raw_sql(AssertSqlSafe(sql.clone())).execute(&mut *connection).await {
                    return Ok(Err(error.to_string()));
                }
            }
            Ok(None) => {
                if let Err(message) = run_in_transaction(connection, sql).await? {
                    return Ok(Err(message));
                }
            }
            Err(problem) => return Ok(Err(problem.to_string())),
        }
    }
    Ok(Ok(()))
}

/// What a generated migration does on a fresh build of the development
/// migrations ([`Verifier::check_generated_migration`]).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct GeneratedMigrationCheck {
    /// The checks, as [`Verifier::run`] reports them.
    pub report: VerificationReport,
    /// After the up SQL, how the schema differs from the desired one
    /// (desired first); `None` when the up SQL failed.
    pub after_up: Option<SchemaComparison>,
}

impl Verifier {
    /// The schema of an empty scratch database: what every new database
    /// has (the scratch setup, the server's template).
    pub async fn empty_schema(&self) -> Result<DatabaseSchema, Error> {
        let database = self.server.create_empty("empty schema").await?;
        let schema = self.schema_of(&database).await;
        self.server.drop_database(&database).await?;
        schema
    }

    /// The schema `sql` builds on an empty scratch database (in one
    /// transaction), or the database's error when it fails.
    pub async fn schema_built_by(&self, sql: &str) -> Result<Result<DatabaseSchema, String>, Error> {
        let database = self.server.create_empty("schema built from SQL").await?;
        let result = async {
            let mut connection = self.connect(&database).await?;
            let result = run_in_transaction(&mut connection, sql).await;
            connection.close().await?;
            match result? {
                Ok(()) => self.schema_of(&database).await.map(Ok),
                Err(message) => Ok(Err(message)),
            }
        }
        .await;
        // Dropped whatever happened.
        let dropped = self.server.drop_database(&database).await;
        result.and_then(|built| dropped.map(|()| built))
    }

    /// Build `release` from scratch (with the application's seed) and
    /// return its schema; the report says why when it cannot be built.
    pub async fn release_schema(
        &self,
        release: ReleaseName,
    ) -> Result<(Option<DatabaseSchema>, VerificationReport), Error> {
        let mut run = VerificationRun { verifier: self, report: VerificationReport::default() };
        let templates = run.build_templates(self.catalog.tree().path_from_root(release), TemplateExtras::NONE).await?;
        let schema = templates.get(&release).map(|template| template.schema.clone());
        drop_templates(self, templates).await?;
        Ok((schema, run.report))
    }

    /// Run a generated migration's `up` SQL on a fresh build of
    /// `release` (normally development) and compare the schema with
    /// `target`'s, then its `down` SQL and compare with the build.
    /// Differences left after either fail the check, unless the migration
    /// says changes were left to a person and a diff of what is left
    /// generates nothing more (then they are a warning, listed).
    pub async fn check_generated_migration(
        &self,
        release: ReleaseName,
        migration: &GeneratedSql<'_>,
        target: &GenerationTarget<'_>,
    ) -> Result<GeneratedMigrationCheck, Error> {
        let mut run = VerificationRun { verifier: self, report: VerificationReport::default() };
        let templates = run.build_templates(self.catalog.tree().path_from_root(release), TemplateExtras::NONE).await?;
        let mut after_up = None;
        let result = match templates.get(&release) {
            None => Ok(()),
            Some(template) => {
                let database = self.server.copy(&template.database, "generated migration").await?;
                let result =
                    self.run_generated_migration(&database, &template.schema, migration, target, &mut run.report).await;
                // Dropped whatever happened.
                let dropped = self.server.drop_database(&database).await;
                result.and_then(|comparison| {
                    after_up = comparison;
                    dropped
                })
            }
        };
        let dropped = drop_templates(self, templates).await;
        result.and(dropped)?;
        Ok(GeneratedMigrationCheck { report: run.report, after_up })
    }

    async fn run_generated_migration(
        &self,
        database: &ScratchDatabase,
        built: &DatabaseSchema,
        migration: &GeneratedSql<'_>,
        target: &GenerationTarget<'_>,
        report: &mut VerificationReport,
    ) -> Result<Option<SchemaComparison>, Error> {
        let mut connection = self.connect(database).await?;
        let result = async {
            let in_scope = |schema: DatabaseSchema| {
                let schema = if target.scope.is_empty() { schema } else { schema.restricted_to(target.scope) };
                schema.without(target.empty)
            };
            // As the migration runs: each file commits on its own.
            if let Err(message) = run_files(&mut connection, migration.up).await? {
                report.fail("the generated up SQL runs", message);
                return Ok(None);
            }
            report.pass("the generated up SQL runs");
            let after = in_scope(DatabaseSchema::capture(&mut connection).await?);
            let comparison = target.desired.compare(&after);
            check_what_is_left(
                report,
                "after the up SQL the schema is the desired one",
                &comparison,
                migration.left_by_hand,
                || SchemaDiff::new(after.clone(), target.desired.clone()),
            )?;
            if !migration.down.is_empty() {
                match run_files(&mut connection, migration.down).await? {
                    Err(message) => report.fail("the generated down SQL runs", message),
                    Ok(()) => {
                        let before = in_scope(built.clone());
                        let back = in_scope(DatabaseSchema::capture(&mut connection).await?);
                        check_what_is_left(
                            report,
                            "the down SQL restores the schema before the up SQL",
                            &before.compare(&back),
                            migration.down_left_by_hand,
                            || SchemaDiff::new(back.clone(), before.clone()),
                        )?;
                    }
                }
            }
            Ok(Some(comparison))
        }
        .await;
        let closed = connection.close().await.map_err(Error::from);
        result.and_then(|comparison| closed.map(|()| comparison))
    }
}

/// Pass when `comparison` finds no difference. When something was left to
/// a person, what is left may differ (a warning) as long as diffing it
/// (`remaining`) generates nothing: otherwise the generated SQL missed
/// something it could do, and the check fails.
fn check_what_is_left(
    report: &mut VerificationReport,
    name: &str,
    comparison: &SchemaComparison,
    left_by_hand: bool,
    remaining: impl FnOnce() -> SchemaDiff,
) -> Result<(), Error> {
    if comparison.is_identical() {
        report.pass(name);
        return Ok(());
    }
    if !left_by_hand {
        report.fail(name, comparison.summary(10));
        return Ok(());
    }
    let left = remaining().generate(&SchemaDiffOptions { no_renames: true, ..Default::default() })?;
    let missed: Vec<&str> = left
        .up
        .iter()
        .flat_map(|file| file.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("--") && !line.starts_with("SET LOCAL"))
        .collect();
    if missed.is_empty() {
        report.warn(name, format!("as expected, what is left by hand still differs: {}", comparison.summary(10)));
    } else {
        report.fail(
            name,
            format!(
                "besides what is left by hand, the SQL misses changes it could make: {}",
                crate::error::printable(&missed.join(" "))
            ),
        );
    }
    Ok(())
}

/// What a generated migration should reach, for
/// [`Verifier::check_generated_migration`].
#[derive(Clone, Copy, Debug)]
pub struct GenerationTarget<'schema> {
    /// The desired schema (limited to `scope`, without `empty`).
    pub desired: &'schema DatabaseSchema,
    /// The schemas compared (empty: all).
    pub scope: &'schema [String],
    /// What an empty scratch database has, left out of comparisons.
    pub empty: &'schema DatabaseSchema,
}

/// A generated migration's SQL, for [`Verifier::check_generated_migration`].
#[derive(Clone, Copy, Debug)]
pub struct GeneratedSql<'sql> {
    /// The up SQL, as files that commit one after another.
    pub up: &'sql [String],
    /// The down SQL files (none: not reversible).
    pub down: &'sql [String],
    /// Some changes are left to a person, so the up SQL alone does not
    /// reach the desired schema.
    pub left_by_hand: bool,
    /// Some changes cannot be undone by the down SQL alone.
    pub down_left_by_hand: bool,
}

async fn drop_templates(verifier: &Verifier, templates: ReleaseTemplates) -> Result<(), Error> {
    for template in templates.into_values() {
        verifier.server.drop_database(&template.database).await?;
    }
    Ok(())
}

impl GeneratedMigrationCheck {
    /// Whether any check failed.
    pub fn has_failures(&self) -> bool {
        self.report.checks().iter().any(|check| matches!(check.outcome, CheckOutcome::Failed(_)))
    }
}
