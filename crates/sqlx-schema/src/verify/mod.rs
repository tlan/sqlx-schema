//! Verification: prove that every possible upgrade gives the same result as
//! a fresh build, without relying on CI.
//!
//! The verifier works on scratch databases ([`ScratchServer`]), either on an
//! existing server or, in tests (the `embedded` feature, as a dev-dependency),
//! on an embedded PostgreSQL:
//!
//! 1. **Catalog**: every release can reach the main head (no missing
//!    forward-port).
//! 2. **Builds**: every release is built from scratch, walking the release
//!    tree. After each release's migrations the application's `seed` runs, so
//!    later migrations migrate real data. After every migration the `xmin` guard and
//!    seal verification run; after every release the invariants.
//! 3. **Reversibility**: on a copy of each release, its migrations are reverted
//!    newest first and the schema is compared with the schema before each migration.
//! 4. **Upgrades**: every possible upgrade between releases runs on a copy.
//!    Upgrades along a release line must give the target's schema.
//!    Upgrades across lines (a patch release to a newer major) run both
//!    orders from the common ancestor with the same data and must give the
//!    same schema and data, which catches backports that do not commute.
//! 5. **Crash checks** (optional): every migration that can stop half-done
//!    is crashed between its numbered files, after its pre phase, after its
//!    first batch, after its code and around (and partway through) a
//!    statement that runs outside a transaction, in both directions, then
//!    resumed or aborted, and the result compared with an uninterrupted run
//!    or with the state before the migration.

mod data;
#[cfg(feature = "embedded")]
mod embedded_server;
mod hooks;
mod schema_builds;
mod scratch_server;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use sqlx::{Connection, PgConnection};
use sqlx_schema_layout::Problems;

pub use crate::schema::{SchemaComparison, SchemaDifference};
pub use data::{DataDifference, DataSnapshot, XminSnapshot};
#[cfg(feature = "embedded")]
pub use embedded_server::{EmbeddedServer, EmbeddedServerSettings};
pub use hooks::{DatabaseState, NoVerificationHooks, VerificationHooks};

/// A table, as schema and name (the schema model's [`QualifiedName`](crate::schema::QualifiedName)).
pub type TableName = crate::schema::QualifiedName;
pub use schema_builds::{GeneratedMigrationCheck, GeneratedSql, GenerationTarget};
pub use scratch_server::{ScratchDatabase, ScratchServer, ScratchServerSource};

use crate::catalog::MigrationCatalog;
use crate::error::Error;
use crate::executor::MigrationExecutor;
use crate::migration::{Direction, ExecutionMode, Migration, MigrationId, Phase};
use crate::migration_code::{FaultInjector, FaultPoint};
use crate::plan::{AppliedMigrationSet, ReachabilityReport, ReleaseMatch, Route};
use crate::release::ReleaseName;
use crate::runner::Runner;
use crate::schema::DatabaseSchema;
use crate::squash::ExecutableSquash;
use crate::state::StateTables;

/// Which optional checks run, and how scratch databases are prepared.
/// Build it with `VerificationOptions { field: value, ..Default::default() }`
/// (or the [`VerifierBuilder`] setters): later versions may add fields.
#[derive(Clone, Debug)]
pub struct VerificationOptions {
    /// Revert each release's migrations newest first and check that the
    /// schema after every down equals the schema before its up (on by
    /// default). Data is not compared.
    pub reversibility_checks: bool,
    /// Crash every phased migration at several points and check that both
    /// resume and abort lead to a correct database (off by default; slow).
    pub crash_checks: bool,
    /// SQL run once in the base database every empty scratch database is
    /// copied from, e.g. `CREATE EXTENSION` for extensions that production
    /// databases have outside the migrations.
    pub scratch_setup_sql: Option<String>,
}

impl Default for VerificationOptions {
    fn default() -> Self {
        VerificationOptions { reversibility_checks: true, crash_checks: false, scratch_setup_sql: None }
    }
}

/// Outcome of one check.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CheckOutcome {
    /// The check found nothing wrong.
    Passed,
    /// Worth a look but not wrong, e.g. a migration that cannot be reverted.
    Warning(String),
    /// The check found a problem; the run should not be trusted to ship.
    Failed(String),
}

/// One named check and its outcome.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct CheckResult {
    /// What was checked, e.g. `upgrade R2 -> R3: invariants and seals`.
    pub name: String,
    /// How it went, with the message for warnings and failures.
    pub outcome: CheckOutcome,
}

/// All check results of a verification run.
#[derive(Clone, Debug, Default)]
pub struct VerificationReport {
    checks: Vec<CheckResult>,
    /// The schema of each release built from scratch (by name), and for a
    /// squash the schema of what it replaces (`squash`).
    built_schemas: BTreeMap<String, DatabaseSchema>,
}

impl VerificationReport {
    fn record(&mut self, name: impl Into<String>, outcome: CheckOutcome) {
        self.checks.push(CheckResult { name: name.into(), outcome });
    }

    fn pass(&mut self, name: impl Into<String>) {
        self.record(name, CheckOutcome::Passed);
    }

    fn warn(&mut self, name: impl Into<String>, message: impl Into<String>) {
        self.record(name, CheckOutcome::Warning(message.into()));
    }

    fn fail(&mut self, name: impl Into<String>, message: impl Into<String>) {
        self.record(name, CheckOutcome::Failed(message.into()));
    }

    /// Record `name` as passed when `problems` is empty, else as failed.
    fn expect_none(&mut self, name: impl Into<String>, problems: impl Into<Problems>) {
        let problems = problems.into();
        if problems.is_empty() {
            self.pass(name);
        } else {
            self.fail(name, problems.join("; "));
        }
    }

    /// The schema `release` had when built from scratch, if it was built;
    /// after [`Verifier::verify_squash`], `squash` names the schema of the
    /// migrations the squash replaces.
    pub fn built_schema(&self, release: &str) -> Option<&DatabaseSchema> {
        self.built_schemas.get(release)
    }

    /// Every check in the order it ran.
    pub fn checks(&self) -> &[CheckResult] {
        &self.checks
    }

    /// Whether any check failed (warnings do not count).
    pub fn has_failures(&self) -> bool {
        self.failures().next().is_some()
    }

    /// The failed checks.
    pub fn failures(&self) -> impl Iterator<Item = &CheckResult> {
        self.checks.iter().filter(|check| matches!(check.outcome, CheckOutcome::Failed(_)))
    }

    fn count(&self, matches: impl Fn(&CheckOutcome) -> bool) -> usize {
        self.checks.iter().filter(|check| matches(&check.outcome)).count()
    }
}

impl fmt::Display for VerificationReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for check in &self.checks {
            match &check.outcome {
                CheckOutcome::Passed => writeln!(formatter, "PASS  {}", check.name)?,
                CheckOutcome::Warning(message) => writeln!(formatter, "WARN  {}: {message}", check.name)?,
                CheckOutcome::Failed(message) => writeln!(formatter, "FAIL  {}: {message}", check.name)?,
            }
        }
        write!(
            formatter,
            "{} passed, {} warnings, {} failed",
            self.count(|outcome| *outcome == CheckOutcome::Passed),
            self.count(|outcome| matches!(outcome, CheckOutcome::Warning(_))),
            self.count(|outcome| matches!(outcome, CheckOutcome::Failed(_))),
        )
    }
}

/// A database built to exactly one release, copied for every check.
struct ReleaseTemplate {
    database: ScratchDatabase,
    schema: DatabaseSchema,
    /// Schema right before each migration of the release ran, for
    /// reversibility; empty unless [`TemplateExtras`] asked for it.
    schema_before_each_migration: Vec<(MigrationId, DatabaseSchema)>,
}

type ReleaseTemplates = BTreeMap<ReleaseName, ReleaseTemplate>;

/// What building the templates keeps besides each finished release, for
/// the checks that will run.
#[derive(Clone, Copy)]
struct TemplateExtras {
    /// The schema before each migration, for the reversibility check (a
    /// dozen catalog queries per migration).
    schema_before_each_migration: bool,
    /// Run the crash checks of each resumable or abortable migration on a
    /// copy of the database right before it (instead of replaying the
    /// release's earlier migrations for each); one copy exists at a time.
    crash_checks: bool,
}

impl TemplateExtras {
    const NONE: TemplateExtras = TemplateExtras { schema_before_each_migration: false, crash_checks: false };
}

/// Schema and data of one database at one moment.
struct DatabaseSnapshot {
    schema: DatabaseSchema,
    data: DataSnapshot,
}

impl DatabaseSnapshot {
    /// Differences in schema and data, as messages.
    fn differences(&self, other: &DatabaseSnapshot) -> Vec<String> {
        let schema = self.schema.compare(&other.schema);
        let mut problems = Vec::new();
        if !schema.is_identical() {
            problems.push(format!("schema differs: {}", schema.summary(5)));
        }
        problems.extend(
            self.data
                .compare(&other.data)
                .into_iter()
                .map(|difference| format!("data of {} differs: {}", difference.table, difference.description)),
        );
        problems
    }
}

/// Runs the verification checks.
pub struct Verifier {
    catalog: Arc<MigrationCatalog>,
    hooks: Arc<dyn VerificationHooks>,
    server: ScratchServer,
    options: VerificationOptions,
}

impl fmt::Debug for Verifier {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Verifier").field("options", &self.options).finish_non_exhaustive()
    }
}

/// Builds and starts a [`Verifier`]:
///
/// ```no_run
/// # use std::sync::Arc;
/// # use sqlx_schema::verify::{ScratchServerSource, VerificationHooks, Verifier};
/// # use sqlx_schema::{Error, MigrationCatalog};
/// # async fn example(
/// #     catalog: Arc<MigrationCatalog>,
/// #     hooks: Arc<dyn VerificationHooks>,
/// #     source: ScratchServerSource,
/// # ) -> Result<(), Error> {
/// let verifier = Verifier::builder(catalog, source).hooks(hooks).crash_checks(true).start().await?;
/// let report = verifier.run().await;
/// verifier.shutdown().await?;
/// println!("{}", report?);
/// # Ok(())
/// # }
/// ```
#[must_use]
pub struct VerifierBuilder {
    catalog: Arc<MigrationCatalog>,
    source: ScratchServerSource,
    hooks: Arc<dyn VerificationHooks>,
    options: VerificationOptions,
}

impl fmt::Debug for VerifierBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VerifierBuilder")
            .field("source", &self.source)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl VerifierBuilder {
    /// The application's hooks (default: [`NoVerificationHooks`]).
    pub fn hooks(mut self, hooks: Arc<dyn VerificationHooks>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Replace every option at once.
    pub fn options(mut self, options: VerificationOptions) -> Self {
        self.options = options;
        self
    }

    /// Crash every phased migration at each crash point and recover.
    pub fn crash_checks(mut self, enabled: bool) -> Self {
        self.options.crash_checks = enabled;
        self
    }

    /// Revert every release's migrations and compare schemas.
    pub fn reversibility_checks(mut self, enabled: bool) -> Self {
        self.options.reversibility_checks = enabled;
        self
    }

    /// SQL run once in the base all scratch databases are copied from.
    pub fn scratch_setup_sql(mut self, sql: impl Into<String>) -> Self {
        self.options.scratch_setup_sql = Some(sql.into());
        self
    }

    /// Connect to or start the scratch server and, when a scratch setup is
    /// given, prepare the base database scratch databases are copied from.
    /// Call [`Verifier::shutdown`] afterwards to remove the scratch databases.
    pub async fn start(self) -> Result<Verifier, Error> {
        let mut server = ScratchServer::start(self.source).await?;
        if let Some(setup_sql) = &self.options.scratch_setup_sql
            && let Err(error) = server.prepare_base(setup_sql).await
        {
            let _ = server.shutdown().await;
            return Err(error);
        }
        Ok(Verifier { catalog: self.catalog, hooks: self.hooks, server, options: self.options })
    }
}

impl Verifier {
    /// Start building a verifier for `catalog` with scratch databases on
    /// `source`, without hooks and with [`VerificationOptions::default`].
    pub fn builder(catalog: Arc<MigrationCatalog>, source: ScratchServerSource) -> VerifierBuilder {
        VerifierBuilder {
            catalog,
            source,
            hooks: Arc::new(NoVerificationHooks),
            options: VerificationOptions::default(),
        }
    }

    /// What the names of this verifier's scratch databases start with
    /// (`migration_verify_<UUIDv7>`): every check drops the databases it
    /// creates, [`Verifier::shutdown`] the rest.
    pub fn scratch_database_prefix(&self) -> &str {
        self.server.name_prefix()
    }

    /// Drop all scratch databases and stop an embedded server.
    pub async fn shutdown(self) -> Result<(), Error> {
        self.server.shutdown().await
    }

    /// Run every check.
    pub async fn run(&self) -> Result<VerificationReport, Error> {
        let mut run = VerificationRun { verifier: self, report: VerificationReport::default() };
        let reachability = ReachabilityReport::compute(&self.catalog);
        run.check_reachability(&reachability);
        run.check_transaction_control();

        let extras = TemplateExtras {
            schema_before_each_migration: self.options.reversibility_checks,
            crash_checks: self.options.crash_checks,
        };
        let templates = run.build_templates(self.catalog.tree().parents_first(), extras).await?;
        run.check_expected_schemas(&templates);
        for (release, template) in &templates {
            run.report.built_schemas.insert(release.to_string(), template.schema.clone());
        }
        if self.options.reversibility_checks {
            for (release, template) in &templates {
                run.check_reversibility(*release, template).await?;
            }
        }
        for route in &reachability.routes {
            if self.catalog.tree().is_ancestor(route.from, route.to) {
                run.check_upgrade_along_line(route, &templates).await?;
            } else {
                run.check_upgrade_across_lines(route, &templates).await?;
            }
        }
        Ok(run.report)
    }

    async fn connect(&self, database: &ScratchDatabase) -> Result<PgConnection, Error> {
        self.server.connect(database).await
    }

    async fn database_state(&self, connection: &mut PgConnection) -> Result<DatabaseState, Error> {
        let records = StateTables::load_all(connection).await?;
        let applied = AppliedMigrationSet::from_database_ids(
            &self.catalog,
            records.iter().filter(|record| record.is_applied()).map(|record| record.migration_id.as_str()),
        );
        let release = ReleaseMatch::identify(&self.catalog, &applied);
        Ok(DatabaseState { applied, release })
    }

    async fn snapshot(&self, database: &ScratchDatabase) -> Result<DatabaseSnapshot, Error> {
        let mut connection = self.connect(database).await?;
        let schema = DatabaseSchema::capture(&mut connection).await?;
        let data = DataSnapshot::capture(
            &mut connection,
            &schema.data_tables(),
            self.hooks.columns_excluded_from_data_comparison(),
        )
        .await?;
        connection.close().await?;
        Ok(DatabaseSnapshot { schema, data })
    }

    async fn schema_of(&self, database: &ScratchDatabase) -> Result<DatabaseSchema, Error> {
        let mut connection = self.connect(database).await?;
        let schema = DatabaseSchema::capture(&mut connection).await?;
        connection.close().await?;
        Ok(schema)
    }

    fn migrations_of(&self, ids: &[MigrationId]) -> Vec<Migration> {
        ids.iter().map(|id| *self.catalog.migration(*id)).collect()
    }

    /// Prove that a squash draft gives the same schema and data as the
    /// development migrations it replaces, and that its down files restore the
    /// base schema.
    pub async fn verify_squash(&self, draft: &ExecutableSquash) -> Result<VerificationReport, Error> {
        let mut run = VerificationRun { verifier: self, report: VerificationReport::default() };
        let tree = self.catalog.tree();
        let (original, squashed, base_schema, base_name) = match draft.base_release {
            Some(base_release) => {
                let templates = run.build_templates(tree.path_from_root(base_release), TemplateExtras::NONE).await?;
                let Some(base) = templates.get(&base_release) else {
                    run.report.fail("squash", format!("{base_release} could not be built"));
                    return Ok(run.report);
                };
                let original = self.server.copy(&base.database, "squash: original development migrations").await?;
                let squashed = self.server.copy(&base.database, "squash: draft migrations").await?;
                (original, squashed, base.schema.clone(), base_release.to_string())
            }
            None => {
                let original = self.server.create_empty("squash: original migrations").await?;
                let squashed = self.server.create_empty("squash: draft migrations").await?;
                let mut connection = self.connect(&squashed).await?;
                let schema = DatabaseSchema::capture(&mut connection).await?;
                connection.close().await?;
                (original, squashed, schema, "an empty database".to_owned())
            }
        };
        let draft_migrations = &draft.migrations;
        let original_ok = run
            .apply_migrations_checked(&original, &self.migrations_of(&draft.replaced_migrations), "squash: original")
            .await?;
        let squashed_ok = run.apply_migrations_checked(&squashed, draft_migrations, "squash: draft").await?;

        if original_ok && squashed_ok {
            let expected = self.snapshot(&original).await?;
            run.report.built_schemas.insert("squash".to_owned(), expected.schema.clone());
            let actual = self.snapshot(&squashed).await?;
            run.report.expect_none(
                "squash draft gives the same schema and data as the development migrations",
                actual.differences(&expected),
            );

            if draft_migrations.iter().all(Migration::is_reversible) {
                let mut connection = self.connect(&squashed).await?;
                let mut problems = Vec::new();
                for migration in draft_migrations.iter().rev() {
                    if let Err(error) =
                        MigrationExecutor::new(*migration, None).run(&mut connection, Direction::Down).await
                    {
                        problems.push(error.to_string());
                        break;
                    }
                }
                if problems.is_empty() {
                    let comparison = DatabaseSchema::capture(&mut connection).await?.compare(&base_schema);
                    if !comparison.is_identical() {
                        problems.push(format!(
                            "schema after reverting the draft differs from {base_name}: {}",
                            comparison.summary(5)
                        ));
                    }
                }
                connection.close().await?;
                run.report.expect_none("squash draft reverts to the base release schema", problems);
            }
        }
        self.server.drop_database(&original).await?;
        self.server.drop_database(&squashed).await?;
        Ok(run.report)
    }

    /// Record `runner`'s database as being exactly at `release`, after
    /// checking that its schema matches a fresh build of that release. Used
    /// after a squash, for databases that ran the replaced development migrations.
    pub async fn stamp(&self, runner: &Runner, release: &str) -> Result<SchemaComparison, Error> {
        let release = runner
            .catalog()
            .find_release(release)
            .ok_or_else(|| Error::Plan(crate::plan::PlanError::UnknownRelease(release.to_owned())))?;
        let mut run = VerificationRun { verifier: self, report: VerificationReport::default() };
        let templates = run.build_templates(self.catalog.tree().path_from_root(release), TemplateExtras::NONE).await?;
        let template = templates.get(&release).ok_or_else(|| {
            let failures: Vec<String> =
                run.report.failures().map(|check| format!("{}: {:?}", check.name, check.outcome)).collect();
            Error::Verification(format!("could not build {release}: {}", failures.join("; ")))
        })?;

        // Compared inside the maintenance session, so nothing can change
        // the schema between the comparison and the stamp.
        runner.write_stamp(release, &template.schema).await
    }
}

/// One verification in progress: the checks record their results in
/// `report` as they run.
struct VerificationRun<'verifier> {
    verifier: &'verifier Verifier,
    report: VerificationReport,
}

impl VerificationRun<'_> {
    /// No migration file (any direction, pre, post or abort) may contain
    /// transaction control: a `COMMIT` would end the runner's transaction
    /// halfway, separating the work from its state update. Needs the
    /// `sql-analysis` feature; without it the check is a warning.
    fn check_transaction_control(&mut self) {
        let name = "no migration file controls transactions";
        if !crate::sql_analysis::ANALYSIS_AVAILABLE {
            self.report.warn(name, "not checked: built without the sql-analysis feature");
            return;
        }
        let mut found = Vec::new();
        for migration in self.verifier.catalog.migrations() {
            for direction in [Direction::Up, Direction::Down] {
                let files = migration.direction_files(direction);
                let sql: Vec<(&str, &str)> = files
                    .pre
                    .iter()
                    .chain(files.post)
                    .chain(files.abort.iter())
                    .map(|file| (file.file_name, file.sql))
                    .collect();
                let analysis = crate::sql_analysis::analyse_migration(&sql);
                found.extend(analysis.transaction_control().map(|statement| {
                    format!(
                        "{}/{}:{}: transaction control must not appear in a migration file",
                        migration.id, statement.file_name, statement.line
                    )
                }));
            }
        }
        self.report.expect_none(name, found);
    }

    /// Each release's expected schema file must describe what the release
    /// builds, and its `schema.sql` must render that file.
    fn check_expected_schemas(&mut self, templates: &ReleaseTemplates) {
        for release in self.verifier.catalog.tree().releases() {
            let Some(expected) = release.expected_schema else { continue };
            let Some(template) = templates.get(&release.name) else { continue };
            let name = format!("{}: the expected schema file matches a fresh build", release.name);
            let expected = match expected.read() {
                Ok(schema) => schema,
                Err(error) => {
                    self.report.fail(name, format!("the file cannot be read: {error}"));
                    continue;
                }
            };
            let built = if expected.scope.is_empty() {
                template.schema.clone()
            } else {
                template.schema.restricted_to(&expected.scope)
            };
            let comparison = expected.compare(&built);
            if comparison.is_identical() {
                self.report.pass(name);
            } else if expected.server_major_version != built.server_major_version {
                self.report.warn(
                    name,
                    format!(
                        "it was written on PostgreSQL {} and this scratch server runs {}, which can print \
                         definitions differently: {}",
                        expected.server_major_version,
                        built.server_major_version,
                        comparison.summary(5)
                    ),
                );
            } else {
                self.report.fail(
                    name,
                    format!("the file (first) is not what {} builds (second): {}", release.name, comparison.summary(5)),
                );
            }
            let Some(sql) = release.expected_schema.and_then(|expected| expected.sql) else { continue };
            let name = format!("{}: schema.sql renders the expected schema file", release.name);
            match expected.to_text(crate::schema::SchemaFormat::Sql) {
                Ok(rendered) if rendered == sqlx_schema_layout::normalized_sql(sql) => self.report.pass(name),
                Ok(_) => self.report.fail(
                    name,
                    format!("it differs; write it again with `schema show --release {} --format sql`", release.name),
                ),
                Err(error) => self.report.fail(name, error.to_string()),
            }
        }
    }

    fn check_reachability(&mut self, reachability: &ReachabilityReport) {
        let main_head = self.verifier.catalog.tree().main_head();
        let name = format!("every release can reach {main_head}");
        if reachability.stranded_releases.is_empty() {
            self.report.pass(name);
            return;
        }
        for stranded in &reachability.stranded_releases {
            let message = format!("{} cannot reach {main_head}: {}", stranded.release, stranded.reason);
            if stranded.development_carries_forward_port {
                self.report.warn(&name, format!("{message} (development already carries the forward-port)"));
            } else {
                self.report.fail(&name, format!("{message}; add a forward-port migration linked with `Satisfies`"));
            }
        }
    }

    /// Apply one migration's up direction and run the per-migration checks. Returns
    /// false (and records a failure) when the migration itself fails.
    async fn apply_migration_checked(
        &mut self,
        connection: &mut PgConnection,
        migration: &Migration,
        context: &str,
    ) -> Result<bool, Error> {
        let sealed_tables = self.verifier.hooks.sealed_tables();
        let before = XminSnapshot::capture(connection, sealed_tables).await?;
        if let Err(error) = MigrationExecutor::new(*migration, None).run(connection, Direction::Up).await {
            self.report.fail(format!("{context}: apply {}", migration.id), error.to_string());
            return Ok(false);
        }
        let after = XminSnapshot::capture(connection, sealed_tables).await?;
        let undeclared: Vec<String> = before
            .tables_with_new_row_versions(&after)
            .into_iter()
            .filter(|table| !migration.definition.tables_receiving_new_xmin.contains(&table.as_str()))
            .collect();
        if !undeclared.is_empty() {
            self.report.fail(
                format!("{context}: xmin declarations of {}", migration.id),
                format!(
                    "writes new row versions in sealed table(s) {} without listing them in tables_receiving_new_xmin",
                    undeclared.join(", ")
                ),
            );
        }
        let state = self.verifier.database_state(connection).await?;
        if let Err(error) = self.verifier.hooks.verify_seals(connection, &state).await {
            self.report.fail(format!("{context}: seals after {}", migration.id), error.to_string());
        }
        Ok(true)
    }

    /// Apply migrations in order; stops at the first failing migration.
    async fn apply_migrations_checked(
        &mut self,
        database: &ScratchDatabase,
        migrations: &[Migration],
        context: &str,
    ) -> Result<bool, Error> {
        let mut connection = self.verifier.connect(database).await?;
        let mut all_applied = true;
        for migration in migrations {
            if !self.apply_migration_checked(&mut connection, migration, context).await? {
                all_applied = false;
                break;
            }
        }
        connection.close().await?;
        Ok(all_applied)
    }

    /// Run invariants and seal verification, recording one check.
    async fn check_invariants_and_seals(&mut self, database: &ScratchDatabase, context: &str) -> Result<(), Error> {
        let mut connection = self.verifier.connect(database).await?;
        let state = self.verifier.database_state(&mut connection).await?;
        let mut problems = Vec::new();
        if let Err(error) = self.verifier.hooks.check_invariants(&mut connection, &state).await {
            problems.push(format!("invariant: {error}"));
        }
        if let Err(error) = self.verifier.hooks.verify_seals(&mut connection, &state).await {
            problems.push(format!("seals: {error}"));
        }
        connection.close().await?;
        self.report.expect_none(format!("{context}: invariants and seals"), problems);
        Ok(())
    }

    /// Build templates for `releases` (parents before children).
    async fn build_templates(
        &mut self,
        releases: Vec<ReleaseName>,
        extras: TemplateExtras,
    ) -> Result<ReleaseTemplates, Error> {
        let tree = self.verifier.catalog.tree();
        let mut templates = ReleaseTemplates::new();
        for release in releases {
            let context = format!("build {release} from scratch");
            let database = match tree.release(release).parent {
                None => self.verifier.server.create_empty(format!("release {release}")).await?,
                Some(parent) => match templates.get(&parent) {
                    Some(parent_template) => {
                        self.verifier.server.copy(&parent_template.database, format!("release {release}")).await?
                    }
                    None => {
                        self.report.warn(&context, format!("skipped because {parent} could not be built"));
                        if extras.crash_checks {
                            self.skip_crash_checks(&tree.release(release).migrations, "its release could not be built");
                        }
                        continue;
                    }
                },
            };

            let mut connection = self.verifier.connect(&database).await?;
            let mut schema_before_each_migration = Vec::new();
            let mut built = true;
            let release_migrations = &tree.release(release).migrations;
            for (position, migration) in self.verifier.migrations_of(release_migrations).into_iter().enumerate() {
                if extras.schema_before_each_migration {
                    schema_before_each_migration.push((migration.id, DatabaseSchema::capture(&mut connection).await?));
                }
                if extras.crash_checks && !crash_checks_of(&migration, Direction::Up).is_empty() {
                    // Copying needs the database free of connections.
                    connection.close().await?;
                    let start = self.verifier.server.copy(&database, format!("crash {} start", migration.id)).await?;
                    self.check_crashes(&migration, Direction::Up, start).await?;
                    connection = self.verifier.connect(&database).await?;
                }
                if !self.apply_migration_checked(&mut connection, &migration, &context).await? {
                    if extras.crash_checks {
                        self.skip_crash_checks(
                            &release_migrations[position + 1..],
                            "its release could not be built up to it",
                        );
                    }
                    built = false;
                    break;
                }
                if extras.crash_checks
                    && migration.is_reversible()
                    && !crash_checks_of(&migration, Direction::Down).is_empty()
                {
                    // The revert of the migration just applied.
                    connection.close().await?;
                    let name = format!("crash {} down start", migration.id);
                    let start = self.verifier.server.copy(&database, name).await?;
                    self.check_crashes(&migration, Direction::Down, start).await?;
                    connection = self.verifier.connect(&database).await?;
                }
            }
            if built && let Err(error) = self.verifier.hooks.seed(&mut connection, release).await {
                self.report.fail(format!("seed {release}"), error.to_string());
                built = false;
            }
            let schema = DatabaseSchema::capture(&mut connection).await?;
            connection.close().await?;

            if built {
                self.report.pass(&context);
                self.check_invariants_and_seals(&database, &format!("release {release}")).await?;
                templates.insert(release, ReleaseTemplate { database, schema, schema_before_each_migration });
            }
        }
        Ok(templates)
    }

    /// Revert the release's migrations newest first on a copy, comparing the
    /// schema with the schema before each migration.
    async fn check_reversibility(&mut self, release: ReleaseName, template: &ReleaseTemplate) -> Result<(), Error> {
        if template.schema_before_each_migration.is_empty() {
            return Ok(());
        }
        let copy = self.verifier.server.copy(&template.database, format!("revert {release}")).await?;
        let mut connection = self.verifier.connect(&copy).await?;
        for (migration_id, schema_before) in template.schema_before_each_migration.iter().rev() {
            let migration = self.verifier.catalog.migration(*migration_id);
            let name = format!("revert {migration_id} ({release})");
            if !migration.is_reversible() {
                self.report
                    .warn(name, "not reversible (no down files); earlier migrations of this release are not reverted");
                break;
            }
            if let Err(error) = MigrationExecutor::new(*migration, None).run(&mut connection, Direction::Down).await {
                self.report.fail(name, error.to_string());
                break;
            }
            let comparison = DatabaseSchema::capture(&mut connection).await?.compare(schema_before);
            if comparison.is_identical() {
                self.report.pass(name);
            } else {
                self.report.fail(name, format!("schema after down differs from before up: {}", comparison.summary(5)));
                break;
            }
        }
        connection.close().await?;
        self.verifier.server.drop_database(&copy).await
    }

    /// An upgrade along one release line must give the target's schema.
    async fn check_upgrade_along_line(&mut self, route: &Route, templates: &ReleaseTemplates) -> Result<(), Error> {
        let context = format!("upgrade {} -> {}", route.from, route.to);
        let (Some(start), Some(target)) = (templates.get(&route.from), templates.get(&route.to)) else {
            self.report.warn(&context, "skipped because a release could not be built");
            return Ok(());
        };
        let database = self.verifier.server.copy(&start.database, &context).await?;
        if self
            .apply_migrations_checked(
                &database,
                &self.verifier.migrations_of(&route.plan.migrations_to_apply),
                &context,
            )
            .await?
        {
            let comparison = self.verifier.schema_of(&database).await?.compare(&target.schema);
            self.report.expect_none(
                format!("{context}: schema matches a fresh {}", route.to),
                if comparison.is_identical() { vec![] } else { vec![comparison.summary(5)] },
            );
            for warning in comparison.column_order_warnings {
                self.report.warn(format!("{context}: column order"), warning);
            }
            self.check_invariants_and_seals(&database, &context).await?;
        }
        self.verifier.server.drop_database(&database).await
    }

    /// An upgrade from another release line must give the same schema and
    /// data as the target line's own order, starting from the common
    /// ancestor with the same data.
    async fn check_upgrade_across_lines(&mut self, route: &Route, templates: &ReleaseTemplates) -> Result<(), Error> {
        let tree = self.verifier.catalog.tree();
        let context = format!("upgrade {} -> {}", route.from, route.to);
        let common_ancestor = tree.lowest_common_ancestor(route.from, route.to);
        let (Some(ancestor), Some(target)) = (templates.get(&common_ancestor), templates.get(&route.to)) else {
            self.report.warn(&context, "skipped because a release could not be built");
            return Ok(());
        };
        let ancestor_length = tree.lineage(common_ancestor).len();

        // The patch line's order: its own migrations, then the computed plan.
        let mut patch_order: Vec<MigrationId> = tree.lineage(route.from)[ancestor_length..].to_vec();
        patch_order.extend(&route.plan.migrations_to_apply);
        // The target line's own order.
        let target_order: Vec<MigrationId> = tree.lineage(route.to)[ancestor_length..].to_vec();

        let through_patch =
            self.verifier.server.copy(&ancestor.database, format!("{context} via {}", route.from)).await?;
        let along_target =
            self.verifier.server.copy(&ancestor.database, format!("{context} along {}", route.to)).await?;
        let patch_ok =
            self.apply_migrations_checked(&through_patch, &self.verifier.migrations_of(&patch_order), &context).await?;
        let target_ok = self
            .apply_migrations_checked(
                &along_target,
                &self.verifier.migrations_of(&target_order),
                &format!("{context} (reference)"),
            )
            .await?;

        if patch_ok && target_ok {
            let patched = self.verifier.snapshot(&through_patch).await?;
            let reference = self.verifier.snapshot(&along_target).await?;
            self.report.expect_none(
                format!("{context}: same schema and data as {}'s own order (from {common_ancestor})", route.to),
                patched.differences(&reference),
            );
            let comparison = patched.schema.compare(&target.schema);
            self.report.expect_none(
                format!("{context}: schema matches a fresh {}", route.to),
                if comparison.is_identical() { vec![] } else { vec![comparison.summary(5)] },
            );
            self.check_invariants_and_seals(&through_patch, &context).await?;
        }
        self.verifier.server.drop_database(&through_patch).await?;
        self.verifier.server.drop_database(&along_target).await
    }

    /// Crash every phased migration at several points, then resume or abort.
    /// Warn that the crash checks of the resumable or abortable migrations
    /// among `migrations` did not run.
    fn skip_crash_checks(&mut self, migrations: &[MigrationId], reason: &str) {
        for migration in self.verifier.migrations_of(migrations) {
            if !crash_checks_of(&migration, Direction::Up).is_empty()
                || (migration.is_reversible() && !crash_checks_of(&migration, Direction::Down).is_empty())
            {
                self.report.warn(format!("crash {}", migration.id), format!("skipped because {reason}"));
            }
        }
    }

    /// Crash `migration`'s `direction` at each fault point and recover, on
    /// copies of `start` (the database right before it), which is dropped
    /// afterwards.
    async fn check_crashes(
        &mut self,
        migration: &Migration,
        direction: Direction,
        start: ScratchDatabase,
    ) -> Result<(), Error> {
        let context = crash_name(migration, direction);
        let state_before = self.verifier.snapshot(&start).await?;

        let uninterrupted = self.verifier.server.copy(&start, format!("{context} reference")).await?;
        let mut connection = self.verifier.connect(&uninterrupted).await?;
        let reference_result = MigrationExecutor::new(*migration, None).run(&mut connection, direction).await;
        connection.close().await?;
        let reference = self.verifier.snapshot(&uninterrupted).await?;
        self.verifier.server.drop_database(&uninterrupted).await?;
        if let Err(error) = reference_result {
            self.report.fail(&context, format!("the migration fails even without a crash: {error}"));
            return self.verifier.server.drop_database(&start).await;
        }

        let scenario =
            CrashScenario { migration: *migration, direction, start, uninterrupted: reference, before: state_before };
        for check in crash_checks_of(migration, direction) {
            self.crash_then(&scenario, check).await?;
        }
        self.verifier.server.drop_database(&scenario.start).await
    }

    /// Crash the scenario's migration on a copy of its start database as
    /// `check` says, recover, and compare with what recovery must give.
    async fn crash_then(&mut self, scenario: &CrashScenario, check: CrashCheck) -> Result<(), Error> {
        let (migration, direction) = (&scenario.migration, scenario.direction);
        let CrashCheck { point, recovery } = check;
        let expected = scenario.expected_after(recovery);
        let name = format!("{} at {point:?}, then {recovery}", crash_name(migration, direction));
        let database = self.verifier.server.copy(&scenario.start, &name).await?;
        let injector = Arc::new(match point {
            FaultPoint::InterruptedPreFile(_) | FaultPoint::InterruptedPostFile(_) => {
                let session = self.verifier.server.connect_options(&database);
                FaultInjector::interrupt_at(migration.id, direction, point, session)
            }
            _ => FaultInjector::fail_at(migration.id, direction, point),
        });
        let mut connection = self.verifier.connect(&database).await?;
        let crashed = MigrationExecutor::new(*migration, Some(injector.clone())).run(&mut connection, direction).await;

        let outcome = match crashed {
            Ok(()) if !injector.has_triggered() => None,
            Ok(()) => Some(Err("the run succeeded although a crash was injected".to_owned())),
            Err(_) => {
                let executor = MigrationExecutor::new(*migration, None);
                let recovered = match recovery {
                    CrashRecovery::Resume => executor.run(&mut connection, direction).await,
                    CrashRecovery::Abort => executor.abort(&mut connection, direction).await,
                };
                Some(recovered.map_err(|error| error.to_string()))
            }
        };
        connection.close().await?;

        match outcome {
            None => {} // The crash point was never reached (e.g. no batches without data).
            Some(Err(message)) => self.report.fail(&name, message),
            Some(Ok(())) => {
                let recovered = self.verifier.snapshot(&database).await?;
                self.report.expect_none(&name, recovered.differences(expected));
            }
        }
        self.verifier.server.drop_database(&database).await
    }
}

/// The name of `migration`'s crash checks in `direction`.
fn crash_name(migration: &Migration, direction: Direction) -> String {
    match direction {
        Direction::Up => format!("crash {}", migration.id),
        Direction::Down => format!("crash {} down", migration.id),
    }
}

/// Where `migration`'s `direction` can stop half-done, and how each stop
/// can be recovered: between its numbered SQL files (always resumable,
/// abortable before post files when the mode is), around and partway
/// through a statement that runs outside a transaction, and, phased, around
/// its code. Empty when it always runs to the end in one transaction.
fn crash_checks_of(migration: &Migration, direction: Direction) -> Vec<CrashCheck> {
    let mode = migration.mode(direction);
    let files = migration.direction_files(direction);
    let count = |count: usize| u32::try_from(count).unwrap_or(u32::MAX);
    let mut stops: Vec<(FaultPoint, Phase)> = Vec::new();
    let outside = |file: &crate::migration::SqlFile| crate::sql_text::outside_transaction(file.sql).ok().flatten();
    // A statement run outside a transaction can stop after the run recorded
    // that it starts it, partway (`VACUUM` never waits to be interrupted)
    // and before it is recorded: the direction is then where it was before
    // the file.
    let around = |stops: &mut Vec<(FaultPoint, Phase)>,
                  statement: crate::sql_text::OutsideTransaction,
                  points: [FaultPoint; 3],
                  before| {
        let [started, interrupted, unrecorded] = points;
        stops.push((started, before));
        if !matches!(statement, crate::sql_text::OutsideTransaction::Vacuum) {
            stops.push((interrupted, before));
        }
        stops.push((unrecorded, before));
    };
    for (index, file) in files.pre.iter().enumerate() {
        if let Some(statement) = outside(file) {
            let number = count(index + 1);
            let points = [
                FaultPoint::StartedPreFile(number),
                FaultPoint::InterruptedPreFile(number),
                FaultPoint::UnrecordedPreFile(number),
            ];
            around(&mut stops, statement, points, Phase::PreFile(count(index)));
        }
    }
    let mut post_statements = Vec::new();
    for (index, file) in files.post.iter().enumerate() {
        if let Some(statement) = outside(file) {
            let number = count(index + 1);
            let before = if index == 0 { Phase::CodeDone } else { Phase::PostFile(count(index)) };
            let points = [
                FaultPoint::StartedPostFile(number),
                FaultPoint::InterruptedPostFile(number),
                FaultPoint::UnrecordedPostFile(number),
            ];
            let first = stops.len();
            around(&mut stops, statement, points, before);
            post_statements.extend(stops[first..].iter().map(|(point, _)| *point));
        }
    }
    for done in 1..files.pre.len() {
        stops.push((FaultPoint::AfterPreFile(count(done)), Phase::PreFile(count(done))));
    }
    if mode == ExecutionMode::SingleTransaction && files.pre.last().and_then(outside).is_some() {
        // The last pre file commits before the code's transaction starts.
        let done = count(files.pre.len());
        stops.push((FaultPoint::AfterPreFile(done), Phase::PreFile(done)));
    }
    if mode == ExecutionMode::SingleTransaction && files.post.first().and_then(outside).is_some() {
        // The code's transaction ends before the first post file.
        stops.push((FaultPoint::AfterCodePhase, Phase::CodeDone));
    }
    if mode != ExecutionMode::SingleTransaction {
        stops.push((FaultPoint::AfterPrePhase, Phase::PreDone));
        stops.push((FaultPoint::AfterBatch(1), Phase::PreDone));
        stops.push((FaultPoint::AfterCodePhase, Phase::PreDone));
    }
    for done in 1..files.post.len() {
        stops.push((FaultPoint::AfterPostFile(count(done)), Phase::PostFile(count(done))));
    }
    let mut checks = Vec::new();
    for (point, phase) in stops {
        if phase.can_resume(mode, migration.has_code()) {
            checks.push(CrashCheck { point, recovery: CrashRecovery::Resume });
        }
        // Once a post file's statement started, the abort refuses.
        if phase.can_abort(mode) && !post_statements.contains(&point) {
            checks.push(CrashCheck { point, recovery: CrashRecovery::Abort });
        }
    }
    checks
}

/// One phased migration, ready for crash checks: the database just before
/// it, and the two results a recovery must reproduce.
struct CrashScenario {
    migration: Migration,
    direction: Direction,
    /// The database before the migration; every check crashes a copy of it.
    start: ScratchDatabase,
    /// The migration run without a crash: what resume must give.
    uninterrupted: DatabaseSnapshot,
    /// The database before the migration: what abort must give.
    before: DatabaseSnapshot,
}

impl CrashScenario {
    fn expected_after(&self, recovery: CrashRecovery) -> &DatabaseSnapshot {
        match recovery {
            CrashRecovery::Resume => &self.uninterrupted,
            CrashRecovery::Abort => &self.before,
        }
    }
}

/// Where to crash, and how to recover.
#[derive(Clone, Copy, Debug)]
struct CrashCheck {
    point: FaultPoint,
    recovery: CrashRecovery,
}

/// How a crash check recovers.
#[derive(Clone, Copy, Debug)]
enum CrashRecovery {
    Resume,
    Abort,
}

impl fmt::Display for CrashRecovery {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            CrashRecovery::Resume => "resume",
            CrashRecovery::Abort => "abort",
        })
    }
}
