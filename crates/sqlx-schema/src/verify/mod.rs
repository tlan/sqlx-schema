//! Verification: prove that every possible upgrade gives the same result as
//! a fresh build, without relying on CI.
//!
//! The verifier works on scratch databases ([`ScratchServer`]), either on an
//! existing server or on an embedded PostgreSQL:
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
//! 5. **Crash checks** (optional): every phased migration is crashed after its pre
//!    phase, after its first batch and after its code, then resumed or
//!    aborted, and the result compared with an uninterrupted run or with the
//!    state before the migration.

mod data;
#[cfg(feature = "embedded")]
mod embedded_server;
mod hooks;
mod schema;
mod scratch_server;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use sqlx::{Connection, PgConnection};

pub use data::{DataDifference, DataSnapshot, XminSnapshot};
#[cfg(feature = "embedded")]
pub use embedded_server::{EmbeddedServer, EmbeddedServerSettings};
pub use hooks::{DatabaseState, NoVerificationHooks, VerificationHooks};
pub use schema::{SchemaComparison, SchemaDifference, SchemaSnapshot, TableName};
pub use scratch_server::{ScratchDatabase, ScratchServer, ScratchServerSource};

use crate::catalog::MigrationCatalog;
use crate::error::Error;
use crate::executor::MigrationExecutor;
use crate::migration::{Direction, Migration, MigrationId};
use crate::migration_code::{FaultInjector, FaultPoint};
use crate::plan::{AppliedMigrationSet, ReachabilityReport, ReleaseMatch, Route};
use crate::release::ReleaseName;
use crate::runner::Runner;
use crate::squash::ExecutableSquash;
use crate::state::StateTables;

/// Which optional checks run, and how scratch databases are prepared.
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
    fn expect_none(&mut self, name: impl Into<String>, problems: Vec<String>) {
        if problems.is_empty() {
            self.pass(name);
        } else {
            self.fail(name, problems.join("; "));
        }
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
    schema: SchemaSnapshot,
    /// Schema right before each migration of the release ran, for reversibility.
    schema_before_each_migration: Vec<(MigrationId, SchemaSnapshot)>,
}

type ReleaseTemplates = BTreeMap<ReleaseName, ReleaseTemplate>;

/// Schema and data of one database at one moment.
struct DatabaseSnapshot {
    schema: SchemaSnapshot,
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

    /// Drop all scratch databases and stop an embedded server.
    pub async fn shutdown(self) -> Result<(), Error> {
        self.server.shutdown().await
    }

    /// Run every check.
    pub async fn run(&self) -> Result<VerificationReport, Error> {
        let mut report = VerificationReport::default();
        let reachability = ReachabilityReport::compute(&self.catalog);
        self.check_reachability(&reachability, &mut report);
        self.check_transaction_control(&mut report);

        let templates = self.build_templates(self.catalog.tree().parents_first(), &mut report).await?;
        if self.options.reversibility_checks {
            for (release, template) in &templates {
                self.check_reversibility(*release, template, &mut report).await?;
            }
        }
        for route in &reachability.routes {
            if self.catalog.tree().is_ancestor(route.from, route.to) {
                self.check_upgrade_along_line(route, &templates, &mut report).await?;
            } else {
                self.check_upgrade_across_lines(route, &templates, &mut report).await?;
            }
        }
        if self.options.crash_checks {
            self.check_crashes(&templates, &mut report).await?;
        }
        Ok(report)
    }

    /// No migration file (any direction, pre, post or abort) may contain
    /// transaction control: a `COMMIT` would end the runner's transaction
    /// halfway, separating the work from its state update. Needs the
    /// `sql-analysis` feature; without it the check is a warning.
    fn check_transaction_control(&self, report: &mut VerificationReport) {
        let name = "no migration file controls transactions";
        if !crate::sql_analysis::ANALYSIS_AVAILABLE {
            report.warn(name, "not checked: built without the sql-analysis feature");
            return;
        }
        let mut found = Vec::new();
        for migration in self.catalog.migrations() {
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
        report.expect_none(name, found);
    }

    fn check_reachability(&self, reachability: &ReachabilityReport, report: &mut VerificationReport) {
        let main_head = self.catalog.tree().main_head();
        let name = format!("every release can reach {main_head}");
        if reachability.stranded_releases.is_empty() {
            report.pass(name);
            return;
        }
        for stranded in &reachability.stranded_releases {
            let message = format!("{} cannot reach {main_head}: {}", stranded.release, stranded.reason);
            if stranded.development_carries_forward_port {
                report.warn(&name, format!("{message} (development already carries the forward-port)"));
            } else {
                report.fail(&name, format!("{message}; add a forward-port migration linked with `Satisfies`"));
            }
        }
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
        let schema = SchemaSnapshot::capture(&mut connection).await?;
        let data = DataSnapshot::capture(
            &mut connection,
            &schema.tables(),
            self.hooks.columns_excluded_from_data_comparison(),
        )
        .await?;
        connection.close().await?;
        Ok(DatabaseSnapshot { schema, data })
    }

    async fn schema_of(&self, database: &ScratchDatabase) -> Result<SchemaSnapshot, Error> {
        let mut connection = self.connect(database).await?;
        let schema = SchemaSnapshot::capture(&mut connection).await?;
        connection.close().await?;
        Ok(schema)
    }

    /// Apply one migration's up direction and run the per-migration checks. Returns
    /// false (and records a failure) when the migration itself fails.
    async fn apply_migration_checked(
        &self,
        connection: &mut PgConnection,
        migration: &Migration,
        context: &str,
        report: &mut VerificationReport,
    ) -> Result<bool, Error> {
        let sealed_tables = self.hooks.sealed_tables();
        let before = XminSnapshot::capture(connection, sealed_tables).await?;
        if let Err(error) = MigrationExecutor::new(*migration, None).run(connection, Direction::Up).await {
            report.fail(format!("{context}: apply {}", migration.id), error.to_string());
            return Ok(false);
        }
        let after = XminSnapshot::capture(connection, sealed_tables).await?;
        let undeclared: Vec<String> = before
            .tables_with_new_row_versions(&after)
            .into_iter()
            .filter(|table| !migration.definition.tables_receiving_new_xmin.contains(&table.as_str()))
            .collect();
        if !undeclared.is_empty() {
            report.fail(
                format!("{context}: xmin declarations of {}", migration.id),
                format!(
                    "writes new row versions in sealed table(s) {} without listing them in tables_receiving_new_xmin",
                    undeclared.join(", ")
                ),
            );
        }
        let state = self.database_state(connection).await?;
        if let Err(error) = self.hooks.verify_seals(connection, &state).await {
            report.fail(format!("{context}: seals after {}", migration.id), error.to_string());
        }
        Ok(true)
    }

    /// Apply migrations in order; stops at the first failing migration.
    async fn apply_migrations_checked(
        &self,
        database: &ScratchDatabase,
        migrations: &[Migration],
        context: &str,
        report: &mut VerificationReport,
    ) -> Result<bool, Error> {
        let mut connection = self.connect(database).await?;
        let mut all_applied = true;
        for migration in migrations {
            if !self.apply_migration_checked(&mut connection, migration, context, report).await? {
                all_applied = false;
                break;
            }
        }
        connection.close().await?;
        Ok(all_applied)
    }

    /// Run invariants and seal verification, recording one check.
    async fn check_invariants_and_seals(
        &self,
        database: &ScratchDatabase,
        context: &str,
        report: &mut VerificationReport,
    ) -> Result<(), Error> {
        let mut connection = self.connect(database).await?;
        let state = self.database_state(&mut connection).await?;
        let mut problems = Vec::new();
        if let Err(error) = self.hooks.check_invariants(&mut connection, &state).await {
            problems.push(format!("invariant: {error}"));
        }
        if let Err(error) = self.hooks.verify_seals(&mut connection, &state).await {
            problems.push(format!("seals: {error}"));
        }
        connection.close().await?;
        report.expect_none(format!("{context}: invariants and seals"), problems);
        Ok(())
    }

    fn migrations_of(&self, ids: &[MigrationId]) -> Vec<Migration> {
        ids.iter().map(|id| *self.catalog.migration(*id)).collect()
    }

    /// Build templates for `releases` (parents before children).
    async fn build_templates(
        &self,
        releases: Vec<ReleaseName>,
        report: &mut VerificationReport,
    ) -> Result<ReleaseTemplates, Error> {
        let tree = self.catalog.tree();
        let mut templates = ReleaseTemplates::new();
        for release in releases {
            let context = format!("build {release} from scratch");
            let database = match tree.release(release).parent {
                None => self.server.create_empty(format!("release {release}")).await?,
                Some(parent) => match templates.get(&parent) {
                    Some(parent_template) => {
                        self.server.copy(&parent_template.database, format!("release {release}")).await?
                    }
                    None => {
                        report.warn(&context, format!("skipped because {parent} could not be built"));
                        continue;
                    }
                },
            };

            let mut connection = self.connect(&database).await?;
            let mut schema_before_each_migration = Vec::new();
            let mut built = true;
            for migration in self.migrations_of(&tree.release(release).migrations) {
                schema_before_each_migration.push((migration.id, SchemaSnapshot::capture(&mut connection).await?));
                if !self.apply_migration_checked(&mut connection, &migration, &context, report).await? {
                    built = false;
                    break;
                }
            }
            if built && let Err(error) = self.hooks.seed(&mut connection, release).await {
                report.fail(format!("seed {release}"), error.to_string());
                built = false;
            }
            let schema = SchemaSnapshot::capture(&mut connection).await?;
            connection.close().await?;

            if built {
                report.pass(&context);
                self.check_invariants_and_seals(&database, &format!("release {release}"), report).await?;
                templates.insert(release, ReleaseTemplate { database, schema, schema_before_each_migration });
            }
        }
        Ok(templates)
    }

    /// Revert the release's migrations newest first on a copy, comparing the
    /// schema with the schema before each migration.
    async fn check_reversibility(
        &self,
        release: ReleaseName,
        template: &ReleaseTemplate,
        report: &mut VerificationReport,
    ) -> Result<(), Error> {
        if template.schema_before_each_migration.is_empty() {
            return Ok(());
        }
        let copy = self.server.copy(&template.database, format!("revert {release}")).await?;
        let mut connection = self.connect(&copy).await?;
        for (migration_id, schema_before) in template.schema_before_each_migration.iter().rev() {
            let migration = self.catalog.migration(*migration_id);
            let name = format!("revert {migration_id} ({release})");
            if !migration.is_reversible() {
                report
                    .warn(name, "not reversible (no down files); earlier migrations of this release are not reverted");
                break;
            }
            if let Err(error) = MigrationExecutor::new(*migration, None).run(&mut connection, Direction::Down).await {
                report.fail(name, error.to_string());
                break;
            }
            let comparison = SchemaSnapshot::capture(&mut connection).await?.compare(schema_before);
            if comparison.is_identical() {
                report.pass(name);
            } else {
                report.fail(name, format!("schema after down differs from before up: {}", comparison.summary(5)));
                break;
            }
        }
        connection.close().await?;
        self.server.drop_database(&copy).await
    }

    /// An upgrade along one release line must give the target's schema.
    async fn check_upgrade_along_line(
        &self,
        route: &Route,
        templates: &ReleaseTemplates,
        report: &mut VerificationReport,
    ) -> Result<(), Error> {
        let context = format!("upgrade {} -> {}", route.from, route.to);
        let (Some(start), Some(target)) = (templates.get(&route.from), templates.get(&route.to)) else {
            report.warn(&context, "skipped because a release could not be built");
            return Ok(());
        };
        let database = self.server.copy(&start.database, &context).await?;
        if self
            .apply_migrations_checked(&database, &self.migrations_of(&route.plan.migrations_to_apply), &context, report)
            .await?
        {
            let comparison = self.schema_of(&database).await?.compare(&target.schema);
            report.expect_none(
                format!("{context}: schema matches a fresh {}", route.to),
                if comparison.is_identical() { vec![] } else { vec![comparison.summary(5)] },
            );
            for warning in comparison.column_order_warnings {
                report.warn(format!("{context}: column order"), warning);
            }
            self.check_invariants_and_seals(&database, &context, report).await?;
        }
        self.server.drop_database(&database).await
    }

    /// An upgrade from another release line must give the same schema and
    /// data as the target line's own order, starting from the common
    /// ancestor with the same data.
    async fn check_upgrade_across_lines(
        &self,
        route: &Route,
        templates: &ReleaseTemplates,
        report: &mut VerificationReport,
    ) -> Result<(), Error> {
        let tree = self.catalog.tree();
        let context = format!("upgrade {} -> {}", route.from, route.to);
        let common_ancestor = tree.lowest_common_ancestor(route.from, route.to);
        let (Some(ancestor), Some(target)) = (templates.get(&common_ancestor), templates.get(&route.to)) else {
            report.warn(&context, "skipped because a release could not be built");
            return Ok(());
        };
        let ancestor_length = tree.lineage(common_ancestor).len();

        // The patch line's order: its own migrations, then the computed plan.
        let mut patch_order: Vec<MigrationId> = tree.lineage(route.from)[ancestor_length..].to_vec();
        patch_order.extend(&route.plan.migrations_to_apply);
        // The target line's own order.
        let target_order: Vec<MigrationId> = tree.lineage(route.to)[ancestor_length..].to_vec();

        let through_patch = self.server.copy(&ancestor.database, format!("{context} via {}", route.from)).await?;
        let along_target = self.server.copy(&ancestor.database, format!("{context} along {}", route.to)).await?;
        let patch_ok =
            self.apply_migrations_checked(&through_patch, &self.migrations_of(&patch_order), &context, report).await?;
        let target_ok = self
            .apply_migrations_checked(
                &along_target,
                &self.migrations_of(&target_order),
                &format!("{context} (reference)"),
                report,
            )
            .await?;

        if patch_ok && target_ok {
            let patched = self.snapshot(&through_patch).await?;
            let reference = self.snapshot(&along_target).await?;
            report.expect_none(
                format!("{context}: same schema and data as {}'s own order (from {common_ancestor})", route.to),
                patched.differences(&reference),
            );
            let comparison = patched.schema.compare(&target.schema);
            report.expect_none(
                format!("{context}: schema matches a fresh {}", route.to),
                if comparison.is_identical() { vec![] } else { vec![comparison.summary(5)] },
            );
            self.check_invariants_and_seals(&through_patch, &context, report).await?;
        }
        self.server.drop_database(&through_patch).await?;
        self.server.drop_database(&along_target).await
    }

    /// Crash every phased migration at several points, then resume or abort.
    async fn check_crashes(&self, templates: &ReleaseTemplates, report: &mut VerificationReport) -> Result<(), Error> {
        let tree = self.catalog.tree();
        for migration in self.catalog.migrations() {
            let mode = migration.mode(Direction::Up);
            if !mode.is_resumable() && !mode.is_abortable() {
                continue;
            }
            let release = tree.release(migration.release);
            let context = format!("crash {}", migration.id);
            let start = match release.parent {
                Some(parent) => match templates.get(&parent) {
                    Some(template) => self.server.copy(&template.database, format!("{context} start")).await?,
                    None => {
                        report.warn(&context, "skipped because the parent release could not be built");
                        continue;
                    }
                },
                None => self.server.create_empty(format!("{context} start")).await?,
            };
            let position =
                release.migrations.iter().position(|id| *id == migration.id).expect("migration belongs to its release");
            if !self
                .apply_migrations_checked(
                    &start,
                    &self.migrations_of(&release.migrations[..position]),
                    &context,
                    report,
                )
                .await?
            {
                self.server.drop_database(&start).await?;
                continue;
            }
            let state_before = self.snapshot(&start).await?;

            let uninterrupted = self.server.copy(&start, format!("{context} reference")).await?;
            let mut connection = self.connect(&uninterrupted).await?;
            let reference_result = MigrationExecutor::new(*migration, None).run(&mut connection, Direction::Up).await;
            connection.close().await?;
            let reference = self.snapshot(&uninterrupted).await?;
            self.server.drop_database(&uninterrupted).await?;
            if let Err(error) = reference_result {
                report.fail(&context, format!("the migration fails even without a crash: {error}"));
                self.server.drop_database(&start).await?;
                continue;
            }

            let scenario =
                CrashScenario { migration: *migration, start, uninterrupted: reference, before: state_before };
            for point in [FaultPoint::AfterPrePhase, FaultPoint::AfterBatch(1), FaultPoint::AfterCodePhase] {
                if mode.is_resumable() {
                    self.crash_then(&scenario, CrashCheck { point, recovery: CrashRecovery::Resume }, report).await?;
                }
                if mode.is_abortable() {
                    self.crash_then(&scenario, CrashCheck { point, recovery: CrashRecovery::Abort }, report).await?;
                }
            }
            self.server.drop_database(&scenario.start).await?;
        }
        Ok(())
    }

    /// Crash the scenario's migration on a copy of its start database as
    /// `check` says, recover, and compare with what recovery must give.
    async fn crash_then(
        &self,
        scenario: &CrashScenario,
        check: CrashCheck,
        report: &mut VerificationReport,
    ) -> Result<(), Error> {
        let migration = &scenario.migration;
        let CrashCheck { point, recovery } = check;
        let expected = scenario.expected_after(recovery);
        let name = format!("crash {} at {point:?}, then {recovery}", migration.id);
        let database = self.server.copy(&scenario.start, &name).await?;
        let injector = Arc::new(FaultInjector::fail_at(migration.id, Direction::Up, point));
        let mut connection = self.connect(&database).await?;
        let crashed =
            MigrationExecutor::new(*migration, Some(injector.clone())).run(&mut connection, Direction::Up).await;

        let outcome = match crashed {
            Ok(()) if !injector.has_triggered() => None,
            Ok(()) => Some(Err("the run succeeded although a crash was injected".to_owned())),
            Err(_) => {
                let executor = MigrationExecutor::new(*migration, None);
                let recovered = match recovery {
                    CrashRecovery::Resume => executor.run(&mut connection, Direction::Up).await,
                    CrashRecovery::Abort => executor.abort(&mut connection, Direction::Up).await,
                };
                Some(recovered.map_err(|error| error.to_string()))
            }
        };
        connection.close().await?;

        match outcome {
            None => {} // The crash point was never reached (e.g. no batches without data).
            Some(Err(message)) => report.fail(&name, message),
            Some(Ok(())) => {
                let recovered = self.snapshot(&database).await?;
                report.expect_none(&name, recovered.differences(expected));
            }
        }
        self.server.drop_database(&database).await
    }

    /// Prove that a squash draft gives the same schema and data as the
    /// development migrations it replaces, and that its down files restore the
    /// base schema.
    pub async fn verify_squash(&self, draft: &ExecutableSquash) -> Result<VerificationReport, Error> {
        let mut report = VerificationReport::default();
        let tree = self.catalog.tree();
        let templates = self.build_templates(tree.path_from_root(draft.base_release), &mut report).await?;
        let Some(base) = templates.get(&draft.base_release) else {
            report.fail("squash", format!("{} could not be built", draft.base_release));
            return Ok(report);
        };

        let original = self.server.copy(&base.database, "squash: original development migrations").await?;
        let squashed = self.server.copy(&base.database, "squash: draft migrations").await?;
        let draft_migrations = &draft.migrations;
        let original_ok = self
            .apply_migrations_checked(
                &original,
                &self.migrations_of(&draft.replaced_migrations),
                "squash: original",
                &mut report,
            )
            .await?;
        let squashed_ok =
            self.apply_migrations_checked(&squashed, draft_migrations, "squash: draft", &mut report).await?;

        if original_ok && squashed_ok {
            let expected = self.snapshot(&original).await?;
            let actual = self.snapshot(&squashed).await?;
            report.expect_none(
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
                    let comparison = SchemaSnapshot::capture(&mut connection).await?.compare(&base.schema);
                    if !comparison.is_identical() {
                        problems.push(format!(
                            "schema after reverting the draft differs from {}: {}",
                            draft.base_release,
                            comparison.summary(5)
                        ));
                    }
                }
                connection.close().await?;
                report.expect_none("squash draft reverts to the base release schema", problems);
            }
        }
        self.server.drop_database(&original).await?;
        self.server.drop_database(&squashed).await?;
        Ok(report)
    }

    /// Record `runner`'s database as being exactly at `release`, after
    /// checking that its schema matches a fresh build of that release. Used
    /// after a squash, for databases that ran the replaced development migrations.
    pub async fn stamp(&self, runner: &Runner, release: &str) -> Result<SchemaComparison, Error> {
        let release = runner
            .catalog()
            .find_release(release)
            .ok_or_else(|| Error::refused(format!("unknown release `{release}`")))?;
        let mut report = VerificationReport::default();
        let templates = self.build_templates(self.catalog.tree().path_from_root(release), &mut report).await?;
        let template = templates.get(&release).ok_or_else(|| {
            let failures: Vec<String> =
                report.failures().map(|check| format!("{}: {:?}", check.name, check.outcome)).collect();
            Error::Verification(format!("could not build {release}: {}", failures.join("; ")))
        })?;

        let mut connection = PgConnection::connect_with(runner.connect_options()).await?;
        let actual = SchemaSnapshot::capture(&mut connection).await?;
        connection.close().await?;

        let comparison = template.schema.compare(&actual);
        if !comparison.is_identical() {
            return Err(Error::refused(format!(
                "the database schema differs from a fresh {release}, not stamping: {}",
                comparison.summary(10)
            )));
        }
        runner.write_stamp(release).await?;
        Ok(comparison)
    }
}

/// One phased migration, ready for crash checks: the database just before
/// it, and the two results a recovery must reproduce.
struct CrashScenario {
    migration: Migration,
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
