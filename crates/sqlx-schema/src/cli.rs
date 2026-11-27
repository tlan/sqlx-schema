//! Command line interface. An application's binary is one line:
//!
//! ```ignore
//! #[tokio::main]
//! async fn main() -> std::process::ExitCode {
//!     sqlx_schema::cli::run_command_line(my_migrations::catalog(), Arc::new(MyHooks)).await
//! }
//! ```

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::str::FromStr;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};
use sqlx::postgres::PgConnectOptions;

use crate::catalog::MigrationCatalog;
use crate::dependencies::DependencyGraph;
use crate::error::Error;
use crate::migration::MigrationId;
use crate::plan::{ReachabilityReport, UpgradePlan};
use crate::release::ReleaseKind;
use crate::runner::{RunOutcome, Runner, RunnerBuilder};
use crate::selection::{SelectionKind, SelectionPlan, SelectionProposal, SelectionRequest};
use crate::sql_analysis::UnanalysedStatement;
use crate::squash::{DraftMigration, ExecutableSquash, SquashDraft, SquashProposal};
use crate::verify::{ScratchServerSource, VerificationHooks, VerificationOptions, VerificationReport, Verifier};

#[derive(Parser)]
#[command(about = "Apply, revert, resume, abort and verify database migrations", long_about = None)]
struct CommandLine {
    /// Database to migrate.
    #[arg(long, env = "DATABASE_URL", global = true)]
    database_url: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show the release tree, possible upgrades and stranded releases (no database needed).
    Releases,
    /// Show which release the database is at, and any half-done migration.
    Status,
    /// Show what each migration depends on (declared, or detected in its SQL) and which statements need review by hand (no database needed).
    Dependencies {
        /// Only this migration.
        #[arg(long)]
        migration: Option<String>,
    },
    /// Show the migrations an upgrade would run.
    Plan {
        /// Target release (default: the newest release).
        #[arg(long)]
        to: Option<String>,
    },
    /// Apply the migrations needed to reach a release.
    Upgrade {
        /// Target release (default: the newest release; use `development` for unreleased migrations).
        #[arg(long)]
        to: Option<String>,
        #[command(flatten)]
        maintenance: MaintenanceArguments,
    },
    /// Revert the most recently applied migrations.
    Revert {
        /// Number of migrations to revert.
        #[arg(long)]
        migrations: usize,
        #[command(flatten)]
        maintenance: MaintenanceArguments,
    },
    /// Finish a half-done migration from where it stopped.
    Resume {
        #[command(flatten)]
        maintenance: MaintenanceArguments,
    },
    /// Undo a half-done migration, returning to the state before it started.
    Abort {
        #[command(flatten)]
        maintenance: MaintenanceArguments,
    },
    /// Verify every release build and every possible upgrade on scratch databases.
    Verify {
        #[command(flatten)]
        server: ScratchServerArguments,
        #[command(flatten)]
        checks: VerifyCheckArguments,
    },
    /// Squash the development migrations into a new release, as a proposal reviewed before it is accepted.
    Squash {
        #[command(subcommand)]
        action: SquashAction,
    },
    /// Build a release from chosen migrations plus what they need: a main-line patch or a backport,
    /// as a proposal reviewed before it is accepted.
    Release {
        #[command(subcommand)]
        action: ReleaseAction,
    },
    /// Record the database as being at a release after checking its schema matches a fresh build.
    Stamp {
        /// The release the database is at.
        #[arg(long = "as")]
        release: String,
        #[command(flatten)]
        server: ScratchServerArguments,
        #[command(flatten)]
        maintenance: MaintenanceArguments,
    },
}

#[derive(Subcommand)]
enum SquashAction {
    /// Write a proposal to `<migrations>/proposals/<release>/` and verify it.
    Propose {
        /// Name of the release the squash becomes, e.g. `R4`.
        #[arg(long)]
        release_name: String,
        /// Prefix for merged migration ids, e.g. `r4` gives `r4_0001_squashed`.
        #[arg(long)]
        migration_prefix: String,
        #[command(flatten)]
        location: MigrationsLocation,
        #[command(flatten)]
        server: ScratchServerArguments,
    },
    /// Verify the (possibly edited) proposal again and, when it is equivalent, make it the new release.
    Accept {
        /// The proposed release, e.g. `R4`.
        release_name: String,
        #[command(flatten)]
        location: MigrationsLocation,
        #[command(flatten)]
        server: ScratchServerArguments,
    },
    /// Delete a proposal.
    Reject {
        /// The proposed release, e.g. `R4`.
        release_name: String,
        #[command(flatten)]
        location: MigrationsLocation,
    },
}

#[derive(Subcommand)]
enum ReleaseAction {
    /// Plan the release and write it to `<migrations>/proposals/<release>/`. With a scratch server
    /// (or --embedded) the resulting release tree is also verified on a database.
    Propose {
        /// Name of the new release, e.g. `R3p1`.
        #[arg(long)]
        release_name: String,
        /// The release it builds on: the main head for a main-line patch, any other release for a
        /// backport.
        #[arg(long)]
        parent: String,
        /// The migrations wanted (comma-separated); what they need is added.
        #[arg(long, value_delimiter = ',', required = true)]
        migrations: Vec<String>,
        /// Id prefix for the copies of a backport, e.g. `r2p2` gives `r2p2_0001_<name>`.
        #[arg(long)]
        copy_prefix: Option<String>,
        #[command(flatten)]
        location: MigrationsLocation,
        #[command(flatten)]
        server: ScratchServerArguments,
    },
    /// Check the proposal is still current (and verify it when a scratch server is given), then make
    /// it the new release.
    Accept {
        /// The proposed release, e.g. `R3p1`.
        release_name: String,
        #[command(flatten)]
        location: MigrationsLocation,
        #[command(flatten)]
        server: ScratchServerArguments,
    },
    /// Delete a proposal.
    Reject {
        /// The proposed release, e.g. `R3p1`.
        release_name: String,
        #[command(flatten)]
        location: MigrationsLocation,
    },
}

#[derive(Args)]
struct MigrationsLocation {
    /// The migrations source directory, holding `releases.toml` (default:
    /// the directory the binary embedded its migrations from).
    #[arg(long)]
    migrations_directory: Option<PathBuf>,
}

impl MigrationsLocation {
    fn directory<'location>(&'location self, catalog: &'location MigrationCatalog) -> Result<&'location Path, Error> {
        match &self.migrations_directory {
            Some(directory) => Ok(directory),
            None if !catalog.source_directory().is_empty() => Ok(Path::new(catalog.source_directory())),
            None => {
                Err(Error::refused("this catalog does not know its migrations directory; set --migrations-directory"))
            }
        }
    }
}

#[derive(Args)]
struct MaintenanceArguments {
    /// Terminate other sessions on the database instead of refusing to run.
    #[arg(long)]
    disconnect_other_sessions: bool,
    /// Seconds a statement may wait for a lock before the run fails (0 waits indefinitely).
    #[arg(long, default_value_t = 60)]
    lock_timeout: u64,
}

impl MaintenanceArguments {
    /// `runner` with these arguments applied.
    fn configure(&self, runner: RunnerBuilder) -> RunnerBuilder {
        runner
            .disconnect_other_sessions(self.disconnect_other_sessions)
            .lock_timeout((self.lock_timeout > 0).then(|| std::time::Duration::from_secs(self.lock_timeout)))
    }
}

/// The optional checks `verify` runs.
#[derive(Args)]
struct VerifyCheckArguments {
    /// Also crash every phased migration at several points and check resume and abort.
    #[arg(long)]
    crash_checks: bool,
    /// Skip reverting migrations.
    #[arg(long)]
    skip_reversibility_checks: bool,
}

impl VerifyCheckArguments {
    fn checks(&self) -> VerificationChecks {
        VerificationChecks { reversibility: !self.skip_reversibility_checks, crash: self.crash_checks }
    }
}

/// Which optional checks a verification runs (see [`VerificationOptions`]).
#[derive(Clone, Copy, Debug)]
struct VerificationChecks {
    /// Revert every release and compare the schemas.
    reversibility: bool,
    /// Crash phased migrations and check resume and abort (slow).
    crash: bool,
}

impl VerificationChecks {
    /// For proposals: reversibility, but not the slow crash checks.
    const PROPOSAL: Self = VerificationChecks { reversibility: true, crash: false };
    /// For `stamp`, which only builds the release it compares with.
    const NONE: Self = VerificationChecks { reversibility: false, crash: false };
}

#[derive(Args)]
struct ScratchServerArguments {
    /// Server for scratch databases: URL of its maintenance database (e.g. postgres://user@host/postgres).
    #[arg(long)]
    scratch_server: Option<String>,
    /// Start an embedded PostgreSQL instead (requires the `embedded` feature).
    #[arg(long)]
    embedded: bool,
    /// PostgreSQL version for the embedded server.
    #[arg(long, default_value = "18")]
    postgres_version: String,
    /// Existing PostgreSQL installation for the embedded server (no download).
    #[arg(long)]
    postgres_installation: Option<PathBuf>,
    /// SQL file run once in the base of all scratch databases, e.g. CREATE EXTENSION statements.
    #[arg(long)]
    scratch_setup: Option<PathBuf>,
}

/// Where and how to verify, resolved from [`ScratchServerArguments`] before
/// anything is written, so wrong arguments never leave half-done work.
struct ScratchVerification {
    source: ScratchServerSource,
    options: VerificationOptions,
}

impl ScratchVerification {
    /// Start a verifier for `catalog` on the scratch server.
    async fn start(self, catalog: Arc<MigrationCatalog>, hooks: Arc<dyn VerificationHooks>) -> Result<Verifier, Error> {
        Verifier::builder(catalog, self.source).hooks(hooks).options(self.options).start().await
    }
}

impl ScratchServerArguments {
    /// Checks the arguments and reads the setup file.
    fn resolve(&self, checks: VerificationChecks) -> Result<ScratchVerification, Error> {
        let scratch_setup_sql = self.scratch_setup.as_ref().map(std::fs::read_to_string).transpose()?;
        Ok(ScratchVerification {
            source: self.source()?,
            options: VerificationOptions {
                reversibility_checks: checks.reversibility,
                crash_checks: checks.crash,
                scratch_setup_sql,
            },
        })
    }

    /// [`ScratchServerArguments::resolve`] when a scratch server was chosen;
    /// `None` when none was (verification is optional for some commands).
    fn resolve_if_given(&self, checks: VerificationChecks) -> Result<Option<ScratchVerification>, Error> {
        let given = self.scratch_server.is_some() || self.embedded;
        given.then(|| self.resolve(checks)).transpose()
    }

    fn source(&self) -> Result<ScratchServerSource, Error> {
        if let Some(url) = &self.scratch_server {
            return Ok(ScratchServerSource::Existing { administration: Box::new(PgConnectOptions::from_str(url)?) });
        }
        if self.embedded {
            return self.embedded_source();
        }
        Err(Error::refused("choose --scratch-server <url> or --embedded"))
    }

    #[cfg(feature = "embedded")]
    fn embedded_source(&self) -> Result<ScratchServerSource, Error> {
        Ok(ScratchServerSource::Embedded(crate::verify::EmbeddedServerSettings {
            version: self.postgres_version.clone(),
            installation_directory: self.postgres_installation.clone(),
        }))
    }

    #[cfg(not(feature = "embedded"))]
    fn embedded_source(&self) -> Result<ScratchServerSource, Error> {
        let _ = (&self.postgres_version, &self.postgres_installation);
        Err(Error::refused("this binary was built without the `embedded` feature; use --scratch-server"))
    }
}

/// Parse the command line and run the command. Returns the process exit code.
pub async fn run_command_line(catalog: Arc<MigrationCatalog>, hooks: Arc<dyn VerificationHooks>) -> ExitCode {
    let command_line = CommandLine::parse();
    let execution = CommandExecution { catalog, hooks, database_url: command_line.database_url };
    match execution.execute(command_line.command).await {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Everything a command needs.
struct CommandExecution {
    catalog: Arc<MigrationCatalog>,
    hooks: Arc<dyn VerificationHooks>,
    database_url: Option<String>,
}

impl CommandExecution {
    /// A runner builder for the database named by `--database-url`.
    fn runner_builder(&self) -> Result<RunnerBuilder, Error> {
        let url = self.database_url.as_deref().ok_or_else(|| Error::refused("set --database-url or DATABASE_URL"))?;
        Ok(Runner::builder(self.catalog.clone(), PgConnectOptions::from_str(url)?))
    }

    /// A runner with default options, for commands that only read.
    fn runner(&self) -> Result<Runner, Error> {
        self.runner_builder()?.build()
    }

    /// A runner for commands that change the database.
    fn maintenance_runner(&self, maintenance: &MaintenanceArguments) -> Result<Runner, Error> {
        maintenance.configure(self.runner_builder()?).build()
    }

    async fn execute(&self, command: Command) -> Result<ExitCode, Error> {
        match command {
            Command::Releases => {
                self.print_releases();
                Ok(ExitCode::SUCCESS)
            }
            Command::Status => self.print_status().await,
            Command::Dependencies { migration } => {
                print_dependencies(&self.catalog, migration.as_deref())?;
                Ok(ExitCode::SUCCESS)
            }
            Command::Plan { to } => {
                let plan = self.runner()?.plan(to.as_deref()).await?;
                print_plan(&plan);
                Ok(ExitCode::SUCCESS)
            }
            Command::Upgrade { to, maintenance } => {
                let outcome = self.maintenance_runner(&maintenance)?.upgrade(to.as_deref()).await?;
                print_outcome("applied", &outcome);
                Ok(ExitCode::SUCCESS)
            }
            Command::Revert { migrations, maintenance } => {
                let outcome = self.maintenance_runner(&maintenance)?.revert(migrations).await?;
                print_outcome("reverted", &outcome);
                Ok(ExitCode::SUCCESS)
            }
            Command::Resume { maintenance } => {
                println!("resumed {}", self.maintenance_runner(&maintenance)?.resume().await?);
                Ok(ExitCode::SUCCESS)
            }
            Command::Abort { maintenance } => {
                println!("aborted {}", self.maintenance_runner(&maintenance)?.abort().await?);
                Ok(ExitCode::SUCCESS)
            }
            Command::Verify { server, checks } => {
                let report = self.verify_catalog(self.catalog.clone(), server.resolve(checks.checks())?).await?;
                println!("{report}");
                Ok(if report.has_failures() { ExitCode::FAILURE } else { ExitCode::SUCCESS })
            }
            Command::Squash { action } => self.squash(action).await,
            Command::Release { action } => self.release(action).await,
            Command::Stamp { release, server, maintenance } => {
                let runner = self.maintenance_runner(&maintenance)?;
                let verification = server.resolve(VerificationChecks::NONE)?;
                let verifier = verification.start(self.catalog.clone(), self.hooks.clone()).await?;
                let result = verifier.stamp(&runner, &release).await;
                let comparison = shut_down(verifier, result).await?;
                for warning in comparison.column_order_warnings {
                    println!("warning: {warning}");
                }
                println!("stamped the database as {release}");
                Ok(ExitCode::SUCCESS)
            }
        }
    }

    fn print_releases(&self) {
        let tree = self.catalog.tree();
        println!("releases (main head: {}):", tree.main_head());
        for release in tree.releases() {
            let kind = if release.kind == ReleaseKind::Development { " (unreleased)" } else { "" };
            let parent = release.parent.map_or_else(|| "-".to_owned(), |parent| parent.to_string());
            let migrations: Vec<&str> = release.migrations.iter().map(|migration| migration.as_str()).collect();
            println!("  {}{kind}  parent {parent}  migrations: {}", release.name, migrations.join(", "));
        }
        let reachability = ReachabilityReport::compute(&self.catalog);
        println!("\npossible upgrades:");
        for route in &reachability.routes {
            let migrations: Vec<&str> =
                route.plan.migrations_to_apply.iter().map(|migration| migration.as_str()).collect();
            println!("  {} -> {}: {}", route.from, route.to, migrations.join(", "));
        }
        for stranded in &reachability.stranded_releases {
            let note = if stranded.development_carries_forward_port { " (fixed in development)" } else { "" };
            println!("\nstranded: {} cannot reach {}: {}{note}", stranded.release, tree.main_head(), stranded.reason);
        }
    }

    async fn print_status(&self) -> Result<ExitCode, Error> {
        let runner = self.runner()?;
        let status = runner.status().await?;
        println!("release:   {}", status.release);
        let applied: Vec<&str> = status.applied_migrations.iter().map(|migration| migration.as_str()).collect();
        println!("applied:   {}", applied.join(", "));
        match &status.half_done {
            Some(half_done) => println!(
                "half-done: {half_done}  can resume: {}  can abort: {}  checkpoint: {}",
                half_done.can_resume,
                half_done.can_abort,
                half_done.checkpoint.as_ref().map_or("-".to_owned(), ToString::to_string)
            ),
            None => println!("half-done: -"),
        }
        for changed in &status.changed_migrations {
            println!("changed:   {} ({}) was edited after it was applied", changed.migration, changed.release);
        }
        match runner.plan(None).await {
            Ok(plan) => print_plan(&plan),
            Err(error) => println!("plan:      {error}"),
        }
        Ok(ExitCode::SUCCESS)
    }

    async fn squash(&self, action: SquashAction) -> Result<ExitCode, Error> {
        match action {
            SquashAction::Propose { release_name, migration_prefix, location, server } => {
                println!("migrations directory: {}", location.directory(&self.catalog)?.display());
                let verification = server.resolve(VerificationChecks::PROPOSAL)?;
                let (mut proposal, draft) = SquashProposal::create(
                    &self.catalog,
                    location.directory(&self.catalog)?,
                    &release_name,
                    &migration_prefix,
                )?;
                print_draft(&draft);
                println!("wrote {}", proposal.directory().display());
                let report = self.verify_squash(&proposal.executable(&self.catalog)?, verification).await?;
                proposal.record_verification(&report)?;
                println!("{report}");
                if report.has_failures() {
                    println!(
                        "\nthe proposal is not equivalent; edit it and run `squash accept {release_name}`, or reject it"
                    );
                    return Ok(ExitCode::FAILURE);
                }
                println!(
                    "\nreview the proposal, then run `squash accept {release_name}` or `squash reject {release_name}`"
                );
                Ok(ExitCode::SUCCESS)
            }
            SquashAction::Accept { release_name, location, server } => {
                println!("migrations directory: {}", location.directory(&self.catalog)?.display());
                let mut proposal = SquashProposal::read(location.directory(&self.catalog)?, &release_name)?;
                let verification = server.resolve(VerificationChecks::PROPOSAL)?;
                let verified = proposal.executable(&self.catalog)?;
                let report = self.verify_squash(&verified, verification).await?;
                println!("{report}");
                if report.has_failures() {
                    proposal.record_verification(&report)?;
                    eprintln!(
                        "error: the proposal for {release_name} is not equivalent to the development migrations; nothing was changed"
                    );
                    return Ok(ExitCode::FAILURE);
                }
                let accepted = proposal.accept(&self.catalog, &verified, &report)?;
                println!("\nrelease {} cut", accepted.release_name);
                println!("added:   {}", accepted.added_migrations.join(", "));
                println!("removed: {}", accepted.removed_migrations.join(", "));
                println!(
                    "rebuild, then run `stamp --as {}` on databases that ran the development migrations",
                    accepted.release_name
                );
                if let Some(leftover) = &accepted.leftover {
                    eprintln!("warning: {leftover}");
                }
                Ok(ExitCode::SUCCESS)
            }
            SquashAction::Reject { release_name, location } => {
                println!("migrations directory: {}", location.directory(&self.catalog)?.display());
                SquashProposal::reject(location.directory(&self.catalog)?, &release_name)?;
                println!("rejected the squash proposal for {release_name}");
                Ok(ExitCode::SUCCESS)
            }
        }
    }

    async fn release(&self, action: ReleaseAction) -> Result<ExitCode, Error> {
        let graph = DependencyGraph::for_catalog(&self.catalog);
        match action {
            ReleaseAction::Propose { release_name, parent, migrations, copy_prefix, location, server } => {
                let request = SelectionRequest { release_name: release_name.clone(), parent, migrations, copy_prefix };
                let verification = server.resolve_if_given(VerificationChecks::PROPOSAL)?;
                let (mut proposal, plan) =
                    SelectionProposal::create(&self.catalog, &graph, location.directory(&self.catalog)?, &request)?;
                print_selection(&plan);
                println!("wrote {}", proposal.directory().display());
                if let Some(verification) = verification {
                    let report = self.verify_selection(&proposal, &graph, verification).await?;
                    proposal.record_verification(&report)?;
                    println!("{report}");
                    if report.has_failures() {
                        println!(
                            "\nthe resulting release tree fails verification; reject the proposal or fix the migrations"
                        );
                        return Ok(ExitCode::FAILURE);
                    }
                } else {
                    println!("not verified on a database (give --scratch-server or --embedded to do so)");
                }
                println!(
                    "\nreview the proposal, then run `release accept {release_name}` or `release reject {release_name}`"
                );
                Ok(ExitCode::SUCCESS)
            }
            ReleaseAction::Accept { release_name, location, server } => {
                println!("migrations directory: {}", location.directory(&self.catalog)?.display());
                let mut proposal = SelectionProposal::read(location.directory(&self.catalog)?, &release_name)?;
                let report = if let Some(verification) = server.resolve_if_given(VerificationChecks::PROPOSAL)? {
                    let report = self.verify_selection(&proposal, &graph, verification).await?;
                    println!("{report}");
                    if report.has_failures() {
                        proposal.record_verification(&report)?;
                        eprintln!("error: the proposal for {release_name} fails verification; nothing was changed");
                        return Ok(ExitCode::FAILURE);
                    }
                    Some(report)
                } else {
                    None
                };
                let accepted = proposal.accept(&self.catalog, &graph, report.as_ref())?;
                println!("\nrelease {} added with {}", accepted.release_name, accepted.migrations.join(", "));
                if !accepted.copied_migrations.is_empty() {
                    println!("copied:  {}", accepted.copied_migrations.join(", "));
                }
                if let Some(leftover) = &accepted.leftover {
                    println!("warning: {leftover}");
                }
                println!("rebuild to use it");
                Ok(ExitCode::SUCCESS)
            }
            ReleaseAction::Reject { release_name, location } => {
                SelectionProposal::reject(location.directory(&self.catalog)?, &release_name)?;
                println!("rejected the release proposal for {release_name}");
                Ok(ExitCode::SUCCESS)
            }
        }
    }

    /// Verify the release tree as it would be after accepting `proposal`.
    async fn verify_selection(
        &self,
        proposal: &SelectionProposal,
        graph: &DependencyGraph,
        verification: ScratchVerification,
    ) -> Result<VerificationReport, Error> {
        let resulting = Arc::new(proposal.resulting_catalog(&self.catalog, graph)?);
        self.verify_catalog(resulting, verification).await
    }

    /// Run every check of `catalog` on the scratch server.
    async fn verify_catalog(
        &self,
        catalog: Arc<MigrationCatalog>,
        verification: ScratchVerification,
    ) -> Result<VerificationReport, Error> {
        let verifier = verification.start(catalog, self.hooks.clone()).await?;
        let report = verifier.run().await;
        shut_down(verifier, report).await
    }

    async fn verify_squash(
        &self,
        squash: &ExecutableSquash,
        verification: ScratchVerification,
    ) -> Result<VerificationReport, Error> {
        let verifier = verification.start(self.catalog.clone(), self.hooks.clone()).await?;
        let report = verifier.verify_squash(squash).await;
        shut_down(verifier, report).await
    }
}

/// Shuts `verifier` down and returns `result`. A failed clean-up (e.g. a
/// scratch database that could not be dropped) is reported as a warning: it
/// must not hide the verification result or the error that ended it.
async fn shut_down<T>(verifier: Verifier, result: Result<T, Error>) -> Result<T, Error> {
    if let Err(error) = verifier.shutdown().await {
        eprintln!("warning: cleaning up the scratch server failed: {error}");
    }
    result
}

fn print_selection(plan: &SelectionPlan) {
    let kind = match plan.kind {
        SelectionKind::MainLine => "main-line patch",
        SelectionKind::Backport => "backport",
    };
    println!("{} on {} ({kind}):", plan.release_name, plan.parent);
    for planned in &plan.migrations {
        let copy = if planned.id == planned.original.as_str() {
            String::new()
        } else {
            format!(" (copy of {})", planned.original)
        };
        let why = if planned.selected { "selected".to_owned() } else { "needed".to_owned() };
        println!("  {}{copy}: {why}", planned.id);
        for edge in &planned.needed_by {
            println!("      by {}: {}", edge.migration, edge.reason);
        }
    }
    if plan.kind == SelectionKind::MainLine {
        let remaining: Vec<&str> = plan.remaining_development.iter().map(|id| id.as_str()).collect();
        println!(
            "development keeps: {}",
            if remaining.is_empty() { "nothing".to_owned() } else { remaining.join(", ") }
        );
    }
    for warning in &plan.warnings {
        println!("warning: {warning}");
    }
}

fn print_draft(draft: &SquashDraft) {
    for migration in &draft.migrations {
        match migration {
            DraftMigration::Merged { id, source_migrations, down_sql, .. } => {
                let sources: Vec<&str> = source_migrations.iter().map(|migration| migration.as_str()).collect();
                let reversible =
                    if down_sql.is_some() { "" } else { " (not reversible: a source migration has no down files)" };
                println!("merged {id} from {}{reversible}", sources.join(", "));
            }
            DraftMigration::Kept { migration, reason } => println!("kept   {migration}: {reason}"),
        }
    }
}

fn print_plan(plan: &UpgradePlan) {
    if plan.is_empty() {
        println!("plan:      nothing to do for {}", plan.target);
        return;
    }
    let migrations: Vec<&str> = plan.migrations_to_apply.iter().map(|migration| migration.as_str()).collect();
    println!("plan:      to {}: {}", plan.target, migrations.join(", "));
    for skipped in &plan.skipped_migrations {
        println!("skipped:   {} (already done by {})", skipped.migration, skipped.satisfied_by);
    }
}

fn print_outcome(verb: &str, outcome: &RunOutcome) {
    for warning in &outcome.warnings {
        println!("warning: {warning}");
    }
    if outcome.migrations.is_empty() {
        println!("nothing to do");
    } else {
        let migrations: Vec<&str> = outcome.migrations.iter().map(|migration| migration.as_str()).collect();
        println!("{verb}: {}", migrations.join(", "));
    }
}

/// The `dependencies` command: every migration (or one) in release order
/// with what it needs and why, then the statements to review by hand.
fn print_dependencies(catalog: &MigrationCatalog, only: Option<&str>) -> Result<(), Error> {
    let graph = DependencyGraph::for_catalog(catalog);
    let migrations: Vec<MigrationId> = match only {
        Some(text) => {
            vec![catalog.find_migration(text).ok_or_else(|| Error::refused(format!("unknown migration `{text}`")))?.id]
        }
        None => catalog.migrations().iter().map(|migration| migration.id).collect(),
    };
    for migration in &migrations {
        println!("{migration}");
        let edges = graph.dependencies_of(*migration);
        if edges.is_empty() {
            println!("  needs nothing");
        }
        for edge in edges {
            println!("  needs {}: {}", edge.depends_on, edge.reason);
        }
    }
    let unanalysed: Vec<(MigrationId, &UnanalysedStatement)> =
        graph.unanalysed().filter(|(migration, _)| migrations.contains(migration)).collect();
    if unanalysed.is_empty() {
        println!("\nevery statement was analysed");
    } else {
        println!("\nreview by hand (not analysed; declare hidden dependencies in migration.toml):");
        for (migration, statement) in unanalysed {
            println!("  {migration}/{statement}");
        }
    }
    Ok(())
}
