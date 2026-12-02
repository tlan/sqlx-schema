//! A ready-made command line over [`Runner`] and the development tools, for
//! programs that want one. Everything it does is also available as library
//! calls ([`Runner`], [`Verifier`], [`crate::squash`], [`crate::selection`]),
//! whose results implement `Display`; use those to build your own interface.
//!
//! [`MigrationCli`] runs it, on the process's arguments or on any argument
//! list (e.g. what follows `migrations` in `controller migrations status`):
//!
//! ```no_run
//! # use std::process::ExitCode;
//! # use std::sync::Arc;
//! # use sqlx_schema::MigrationCatalog;
//! # use sqlx_schema::cli::MigrationCli;
//! # use sqlx_schema::sqlx::postgres::PgConnectOptions;
//! # async fn example(catalog: Arc<MigrationCatalog>, options: PgConnectOptions, rest: Vec<String>) -> ExitCode {
//! // Operations only (status, check, plan, upgrade, downgrade, ...) on a
//! // database the program chooses:
//! MigrationCli::new(catalog)
//!     .connect_options(options)
//!     .run_with_args(std::iter::once("controller migrations".to_owned()).chain(rest))
//!     .await
//! # }
//! ```
//!
//! [`MigrationCli::development_commands`] adds `verify`, `squash`,
//! `release` and `dependencies`, for the project's own development binary.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::sync::Arc;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, PgConnection};

use crate::adoption::SchemaAdoption;
use crate::catalog::MigrationCatalog;
use crate::dependencies::DependencyGraph;
use crate::error::{Error, FileContext, printable};
use crate::generation::MigrationGeneration;
use crate::migration::MigrationId;
use crate::plan::ReachabilityReport;
use crate::release::DEVELOPMENT_RELEASE;
use crate::release_cut::ReleaseCut;
use crate::release_retire::{ReleaseRetirement, RetireRequest};
use crate::runner::{Runner, RunnerBuilder, RunnerOptions, StartupPolicy};
use crate::schema::{DatabaseSchema, RenameAnswer, RenameQuestion, SchemaDiffOptions, SchemaFormat};
use crate::schema_check::SchemaCheck;
use crate::selection::{SelectionProposal, SelectionRequest, VerifiedSelection};
use crate::squash::{ExecutableSquash, SquashProposal, SquashRequest, VerifiedSquash};
use crate::verify::{
    NoVerificationHooks, ScratchServerSource, VerificationHooks, VerificationOptions, VerificationReport, Verifier,
};
use sqlx_schema_layout::{MigrationsLayout, RecordKind};

/// Exit code of `check` when the database is usable but migrations are
/// pending. Other failures exit with 1, invalid arguments with 2.
pub const CHECK_PENDING_EXIT_CODE: u8 = 3;

/// Exit code for invalid arguments (clap's).
const INVALID_ARGUMENTS_EXIT_CODE: u8 = 2;

/// Exit code of `check` when a migration run is in progress (another
/// process holds the run lock): check again once it has finished.
pub const CHECK_IN_PROGRESS_EXIT_CODE: u8 = 4;

/// Operations only.
#[derive(Parser)]
#[command(about = "Show, check, upgrade and downgrade the database's migrations", long_about = None)]
struct OperationsCommandLine {
    /// Database to migrate (the value of DATABASE_URL is never shown, it may hold a password).
    #[arg(long, env = "DATABASE_URL", hide_env_values = true, global = true)]
    database_url: Option<String>,

    #[command(subcommand)]
    command: OperationCommand,
}

/// Operations and development commands.
#[derive(Parser)]
#[command(about = "Apply, revert, resume, abort and verify database migrations", long_about = None)]
struct FullCommandLine {
    /// Database to migrate (the value of DATABASE_URL is never shown, it may hold a password).
    #[arg(long, env = "DATABASE_URL", hide_env_values = true, global = true)]
    database_url: Option<String>,

    #[command(subcommand)]
    command: FullCommand,
}

#[derive(Subcommand)]
enum FullCommand {
    #[command(flatten)]
    Operation(OperationCommand),
    #[command(flatten)]
    Development(DevelopmentCommand),
}

/// Commands for running a deployed database.
#[derive(Subcommand)]
enum OperationCommand {
    /// Show the release tree, possible upgrades and stranded releases (no database needed).
    Releases,
    /// Show which release the database is at, and any half-done migration.
    Status,
    /// Check that the database is at the release this build expects, without changing anything.
    /// Exits 0 when it is, 3 when migrations are pending (`upgrade` fixes that), 4 while a migration
    /// run is in progress, and 1 when the database cannot be used as it is (half-done or changed
    /// migrations, migrations this build does not know, another release line).
    Check {
        /// The expected release (default: the release this build expects).
        #[arg(long)]
        to: Option<String>,
    },
    /// Show the migrations an upgrade (or, to an earlier release, a downgrade) would run.
    Plan {
        /// Target release (default: the release this build expects).
        #[arg(long)]
        to: Option<String>,
    },
    /// Apply the migrations needed to reach a release.
    Upgrade {
        /// Target release (default: everything this build has: `development` when it has unreleased
        /// migrations, else the newest release; give an older release to stop there).
        #[arg(long)]
        to: Option<String>,
        #[command(flatten)]
        maintenance: MaintenanceArguments,
        #[command(flatten)]
        schema_checks: SchemaCheckArguments,
    },
    /// Show a schema, or check the database's schema against its release's expected schema.
    Schema {
        #[command(subcommand)]
        action: SchemaAction,
    },
    /// Revert, newest first, every migration that is not part of an earlier release.
    Downgrade {
        /// The release to go down to.
        #[arg(long)]
        to: String,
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
enum SchemaAction {
    /// Show the database's schema (or a release's expected schema, or a schema file) as JSON, YAML or SQL.
    Show {
        /// Show this release's expected schema instead of the database's.
        #[arg(long, conflicts_with = "file")]
        release: Option<String>,
        /// Show this schema file (JSON or YAML) instead of the database's.
        #[arg(long)]
        file: Option<PathBuf>,
        /// `json`, `yaml` or `sql`.
        #[arg(long, default_value = "json", value_parser = parse_schema_format)]
        format: SchemaFormat,
        /// Write it to this file instead of printing it.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Compare the database's schema with the expected schema of the release it is at (exits 1 when
    /// they differ).
    Verify,
}

/// `json`, `yaml` or `sql`.
fn parse_schema_format(text: &str) -> Result<SchemaFormat, String> {
    SchemaFormat::parse(text).ok_or_else(|| "expected json, yaml or sql".to_owned())
}

/// `off`, `warn` or `refuse`.
fn parse_schema_check(text: &str) -> Result<SchemaCheck, String> {
    match text {
        "off" => Ok(SchemaCheck::NotChecked),
        "warn" => Ok(SchemaCheck::Warn),
        "refuse" => Ok(SchemaCheck::Refuse),
        _ => Err("expected off, warn or refuse".to_owned()),
    }
}

/// Schema checks around an upgrade; flags that are not given keep the program's [`RunnerOptions`].
#[derive(Args)]
struct SchemaCheckArguments {
    /// Compare the schema with the release's expected schema before the upgrade: `off`, `warn` or
    /// `refuse` (default: off, or what the program configured).
    #[arg(long, value_parser = parse_schema_check)]
    schema_check_before: Option<SchemaCheck>,
    /// Compare the schema with the target's expected schema after the upgrade: `off`, `warn` or
    /// `refuse`.
    #[arg(long, value_parser = parse_schema_check)]
    schema_check_after: Option<SchemaCheck>,
}

impl SchemaCheckArguments {
    fn configure(&self, mut runner: RunnerBuilder) -> RunnerBuilder {
        if let Some(check) = self.schema_check_before {
            runner = runner.schema_check_before_upgrade(check);
        }
        if let Some(check) = self.schema_check_after {
            runner = runner.schema_check_after_upgrade(check);
        }
        runner
    }
}

/// Commands for the project's developers: they need the migrations source
/// directory or scratch databases.
#[derive(Subcommand)]
enum DevelopmentCommand {
    /// Show what each migration depends on (declared, or detected in its SQL) and which statements need review by hand (no database needed).
    Dependencies {
        /// Only this migration.
        #[arg(long)]
        migration: Option<String>,
    },
    /// Verify every release build and every possible upgrade on scratch databases.
    Verify {
        #[command(flatten)]
        server: ScratchServerArguments,
        #[command(flatten)]
        checks: VerifyCheckArguments,
    },
    /// Merge development migrations into fewer (development only), as a proposal reviewed before it is
    /// accepted.
    Squash {
        #[command(subcommand)]
        action: SquashAction,
    },
    /// Start the migration set from a database that has no migrations: its schema becomes the first
    /// development migration, checked on a scratch database before it is written. Then `release cut`
    /// and `stamp` each existing database.
    Adopt {
        /// The database to adopt (only read). Prefer the environment variable for a password.
        #[arg(long, env = "SQLX_SCHEMA_ADOPT_FROM_URL", hide_env_values = true)]
        from: String,
        /// The migration's description.
        #[arg(long, default_value = "baseline")]
        name: String,
        #[command(flatten)]
        location: MigrationsLocation,
        #[command(flatten)]
        server: ScratchServerArguments,
    },
    /// Write a development migration that turns what the development migrations build into the schema
    /// of a database changed by hand (checked on a scratch database). A dropped column and an added one
    /// of the same type may be a rename: it asks, or takes --rename / --no-renames.
    Generate {
        /// The database with the desired schema (only read). Prefer the environment variable for a
        /// password.
        #[arg(long, env = "SQLX_SCHEMA_GENERATE_FROM_URL", hide_env_values = true)]
        from: String,
        /// The migration's description, e.g. `add_phone`.
        #[arg(long)]
        name: String,
        /// A dropped column or table that was renamed, e.g. `person.full_name=display_name`, or
        /// `person.full_name=` when it was not (repeat for several).
        #[arg(long = "rename")]
        renames: Vec<String>,
        /// Every dropped column and table not named with --rename was dropped, not renamed.
        #[arg(long)]
        no_renames: bool,
        /// When enum labels are removed or reordered, rewrite a table PostgreSQL cannot change in
        /// place (a partition key using the enum; a generated column before PostgreSQL 17): it is
        /// created again and every row copied, under a lock blocking all access to it. Without
        /// this, such a table is left to do by hand.
        #[arg(long)]
        allow_table_rewrite: bool,
        #[command(flatten)]
        location: MigrationsLocation,
        #[command(flatten)]
        server: ScratchServerArguments,
    },
    /// Releases: cut development into a release, retire end-of-life releases, or build a release from
    /// chosen migrations plus what they need (a main-line patch or a backport, as a reviewed proposal).
    Release {
        #[command(subcommand)]
        action: ReleaseAction,
    },
}

#[derive(Subcommand)]
enum SquashAction {
    /// Merge the development migrations into fewer, write the result to
    /// `<migrations>/proposals/development/` and verify it.
    Propose {
        /// How to record what each merged migration replaced, so databases that ran those are recognised:
        /// `hash` (a fingerprint that reveals nothing), `hash+ids` (names them) or `none` (such
        /// databases need `stamp`).
        #[arg(long, default_value = "hash+ids", value_parser = parse_record_kind)]
        record: RecordKind,
        #[command(flatten)]
        location: MigrationsLocation,
        #[command(flatten)]
        server: ScratchServerArguments,
    },
    /// Verify the (possibly edited) proposal again and, when it is equivalent, replace the development
    /// migrations with it.
    Accept {
        #[command(flatten)]
        location: MigrationsLocation,
        #[command(flatten)]
        server: ScratchServerArguments,
    },
    /// Delete the proposal.
    Reject {
        #[command(flatten)]
        location: MigrationsLocation,
    },
}

/// `hash`, `hash+ids` or `none`.
fn parse_record_kind(text: &str) -> Result<RecordKind, String> {
    RecordKind::parse(text).ok_or_else(|| "expected hash, hash+ids or none".to_owned())
}

#[derive(Subcommand)]
enum ReleaseAction {
    /// Make every development migration part of a new release (the last step on the main line before
    /// branching for it): verifies the build, then moves `dev/` into `rel/<release>/` under the same
    /// ids and records the release, with its checksums, in the settings file.
    Cut {
        /// Name of the new release, e.g. `R4` or `1.4.0`.
        release_name: String,
        /// What happens to the records of what squashed development migrations replaced: `hash` turns
        /// named ones into one fingerprint (nothing about development work stays readable), `hash+ids`
        /// keeps them, `none` drops them.
        #[arg(long, default_value = "hash", value_parser = parse_record_kind)]
        squash_records: RecordKind,
        #[command(flatten)]
        location: MigrationsLocation,
        #[command(flatten)]
        server: ScratchServerArguments,
    },
    /// Retire end-of-life releases: the lineage of the oldest release still supported (--into) becomes
    /// one SQL baseline migration, verified against the full history from an empty database; the
    /// releases before it, and the side lines named with --retire, are removed.
    Retire {
        /// The oldest release still supported, e.g. `R2`.
        #[arg(long)]
        into: String,
        /// Releases on other lines that are end of life too (comma-separated).
        #[arg(long, value_delimiter = ',')]
        retire: Vec<String>,
        /// How the baseline records what it replaced: `hash` (reveals nothing) or `hash+ids`.
        #[arg(long, default_value = "hash", value_parser = parse_record_kind)]
        record: RecordKind,
        #[command(flatten)]
        location: MigrationsLocation,
        #[command(flatten)]
        server: ScratchServerArguments,
    },
    /// Propose a release from chosen migrations (--migrations) and what they need, written to
    /// `<migrations>/proposals/<release>/`. With a scratch server the resulting
    /// release tree is also verified on a database.
    Propose {
        /// Name of the new release, e.g. `R3p1`.
        #[arg(long)]
        release_name: String,
        /// The release it builds on: the main head for a main-line patch, any other release for a
        /// backport.
        #[arg(long)]
        parent: String,
        /// The migrations wanted (comma-separated); what they need is added. A backport copies them
        /// under new ids that follow the naming scheme.
        #[arg(long, value_delimiter = ',', required = true)]
        migrations: Vec<String>,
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
    /// The crate directory of the migration set, holding its settings file and migrations folder
    /// (default: where the binary embedded them from).
    #[arg(long)]
    source_directory: Option<PathBuf>,
}

impl MigrationsLocation {
    fn layout(&self, catalog: &MigrationCatalog) -> Result<MigrationsLayout, Error> {
        let layout = match (&self.source_directory, catalog.source()) {
            (Some(directory), Some(source)) => source.layout_in(directory),
            (None, Some(source)) => source.layout(),
            (Some(directory), None) => {
                MigrationsLayout::locate(directory).map_err(|error| Error::refused(error.problems.join("; ")))?.0
            }
            (None, None) => {
                return Err(Error::refused("this catalog does not know where its files are; set --source-directory"));
            }
        };
        println!("migration set: {}", layout.crate_directory.display());
        Ok(layout)
    }
}

#[derive(Args)]
struct MaintenanceArguments {
    /// Terminate other sessions on the database instead of refusing to run.
    #[arg(long)]
    disconnect_other_sessions: bool,
    /// Seconds a statement may wait for a lock before the run fails (0 waits indefinitely; default 60
    /// or what the program configured).
    #[arg(long)]
    lock_timeout: Option<u64>,
}

impl MaintenanceArguments {
    /// `runner` with the arguments that were given applied; the others keep
    /// the program's [`RunnerOptions`].
    fn configure(&self, mut runner: RunnerBuilder) -> RunnerBuilder {
        if self.disconnect_other_sessions {
            runner = runner.disconnect_other_sessions(true);
        }
        if let Some(seconds) = self.lock_timeout {
            runner = runner.lock_timeout((seconds > 0).then(|| std::time::Duration::from_secs(seconds)));
        }
        runner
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
    /// Prefer the environment variable (or PGPASSWORD / .pgpass) for a password: arguments are visible
    /// to other users in process listings.
    #[arg(long, env = "SQLX_SCHEMA_SCRATCH_SERVER_URL", hide_env_values = true)]
    scratch_server: Option<String>,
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
        let scratch_setup_sql =
            self.scratch_setup.as_ref().map(|path| std::fs::read_to_string(path).at(path)).transpose()?;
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
        self.scratch_server.is_some().then(|| self.resolve(checks)).transpose()
    }

    fn source(&self) -> Result<ScratchServerSource, Error> {
        let Some(url) = &self.scratch_server else {
            return Err(Error::refused(
                "give --scratch-server <url> (or SQLX_SCHEMA_SCRATCH_SERVER_URL): a server where scratch databases may be created",
            ));
        };
        Ok(ScratchServerSource::Existing { administration: Box::new(PgConnectOptions::from_str(url)?) })
    }
}

/// The ready-made command line, configured by the program that offers it.
///
/// A controller offering the operations under its own command line, on the
/// database it knows (`controller migrations status`):
///
/// ```no_run
/// # use std::process::ExitCode;
/// # use std::sync::Arc;
/// # use std::time::Duration;
/// # use sqlx_schema::cli::MigrationCli;
/// # use sqlx_schema::sqlx::postgres::PgConnectOptions;
/// # use sqlx_schema::{MigrationCatalog, RunnerOptions};
/// # async fn example(catalog: Arc<MigrationCatalog>, options: PgConnectOptions, rest: Vec<String>) -> ExitCode {
/// MigrationCli::new(catalog)
///     .connect_options(options)
///     .runner_options(RunnerOptions { lock_timeout: Some(Duration::from_secs(10)), ..Default::default() })
///     .run_with_args(std::iter::once("controller migrations".to_owned()).chain(rest))
///     .await
/// # }
/// ```
#[must_use]
pub struct MigrationCli {
    catalog: Arc<MigrationCatalog>,
    connect_options: Option<PgConnectOptions>,
    development_hooks: Option<Arc<dyn VerificationHooks>>,
    runner_options: RunnerOptions,
}

impl std::fmt::Debug for MigrationCli {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MigrationCli")
            .field("connect_options", &self.connect_options.as_ref().map(crate::connection::Redacted))
            .field("development_commands", &self.development_hooks.is_some())
            .field("runner_options", &self.runner_options)
            .finish_non_exhaustive()
    }
}

impl MigrationCli {
    /// Operations only (`releases`, `status`, `check`, `plan`, `upgrade`,
    /// `downgrade`, `revert`, `resume`, `abort`, `stamp`), connecting to
    /// `--database-url` or `DATABASE_URL`.
    pub fn new(catalog: Arc<MigrationCatalog>) -> Self {
        MigrationCli {
            catalog,
            connect_options: None,
            development_hooks: None,
            runner_options: RunnerOptions::default(),
        }
    }

    /// Connect to this database. `--database-url` and `DATABASE_URL` are
    /// then not offered: the program decides where its database is.
    pub fn connect_options(mut self, options: PgConnectOptions) -> Self {
        self.connect_options = Some(options);
        self
    }

    /// How commands run (lock timeout, disconnecting other sessions, the release
    /// this build expects, ...). Command-line flags such as `--lock-timeout`
    /// override what they name.
    pub fn runner_options(mut self, options: RunnerOptions) -> Self {
        self.runner_options = options;
        self
    }

    /// The release this build expects (see
    /// [`RunnerOptions::target_release`]); by default everything the build
    /// contains (development when it has migrations, else the main head).
    pub fn target_release(mut self, release: impl Into<String>) -> Self {
        self.runner_options.target_release = Some(release.into());
        self
    }

    /// Also offer the development commands (`verify`, `squash`, `release`,
    /// `dependencies`); `hooks` seed and check the scratch databases.
    pub fn development_commands(mut self, hooks: Arc<dyn VerificationHooks>) -> Self {
        self.development_hooks = Some(hooks);
        self
    }

    /// Run on the process's arguments.
    pub async fn run(self) -> ExitCode {
        self.run_with_args(std::env::args_os()).await
    }

    /// Run on `args`. The first is the program name shown in help and
    /// usage, as in `std::env::args`. Prints the result, errors to stderr,
    /// and returns the exit code: 0, 1 for a failed command, 2 for invalid
    /// arguments, [`CHECK_PENDING_EXIT_CODE`] and [`CHECK_IN_PROGRESS_EXIT_CODE`] from `check`. Never exits the
    /// process itself.
    pub async fn run_with_args<I, T>(self, args: I) -> ExitCode
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        match self.parse(args) {
            Ok(ParsedCommandLine { database_url, command }) => {
                let program_chooses_database = self.connect_options.is_some();
                if program_chooses_database && database_url.is_some() {
                    eprintln!("error: this program chooses the database; --database-url is not accepted");
                    return ExitCode::from(INVALID_ARGUMENTS_EXIT_CODE);
                }
                let execution = CommandExecution {
                    catalog: self.catalog,
                    hooks: self.development_hooks.unwrap_or_else(|| Arc::new(NoVerificationHooks)),
                    database_url,
                    connect_options: self.connect_options,
                    runner_options: self.runner_options,
                };
                match execution.execute(command).await {
                    Ok(exit_code) => exit_code,
                    Err(error) => {
                        eprintln!("error: {}", printable(&error.to_string()));
                        ExitCode::FAILURE
                    }
                }
            }
            Err(error) => {
                let _ = error.print();
                ExitCode::from(u8::try_from(error.exit_code()).unwrap_or(INVALID_ARGUMENTS_EXIT_CODE))
            }
        }
    }

    /// Parse with the command set this CLI offers, hiding `--database-url`
    /// (and not reading `DATABASE_URL`) when the program chooses the database.
    fn parse<I, T>(&self, args: I) -> Result<ParsedCommandLine, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let program_chooses_database = self.connect_options.is_some();
        let adjust = |command: clap::Command| {
            if program_chooses_database {
                command.mut_arg("database_url", |argument| argument.hide(true).env(None::<&str>))
            } else {
                command
            }
        };
        if self.development_hooks.is_some() {
            let mut matches = adjust(FullCommandLine::command()).try_get_matches_from(args)?;
            let command_line = FullCommandLine::from_arg_matches_mut(&mut matches)?;
            Ok(ParsedCommandLine { database_url: command_line.database_url, command: command_line.command })
        } else {
            let mut matches = adjust(OperationsCommandLine::command()).try_get_matches_from(args)?;
            let command_line = OperationsCommandLine::from_arg_matches_mut(&mut matches)?;
            Ok(ParsedCommandLine {
                database_url: command_line.database_url,
                command: FullCommand::Operation(command_line.command),
            })
        }
    }
}

/// The global arguments and the command, whichever command set was offered.
struct ParsedCommandLine {
    database_url: Option<String>,
    command: FullCommand,
}

/// Everything a command needs.
struct CommandExecution {
    catalog: Arc<MigrationCatalog>,
    hooks: Arc<dyn VerificationHooks>,
    database_url: Option<String>,
    connect_options: Option<PgConnectOptions>,
    runner_options: RunnerOptions,
}

impl CommandExecution {
    /// A runner builder for the program's database, or the one named by `--database-url`.
    fn runner_builder(&self) -> Result<RunnerBuilder, Error> {
        let options = match (&self.connect_options, &self.database_url) {
            (Some(options), _) => options.clone(),
            (None, Some(url)) => PgConnectOptions::from_str(url)?,
            (None, None) => return Err(Error::refused("set --database-url or DATABASE_URL")),
        };
        Ok(Runner::builder(self.catalog.clone(), options).options(self.runner_options.clone()))
    }

    /// A runner with the program's options, for commands that only read.
    fn runner(&self) -> Result<Runner, Error> {
        self.runner_builder()?.build()
    }

    /// A runner for commands that change the database.
    fn maintenance_runner(&self, maintenance: &MaintenanceArguments) -> Result<Runner, Error> {
        maintenance.configure(self.runner_builder()?).build()
    }

    async fn execute(&self, command: FullCommand) -> Result<ExitCode, Error> {
        match command {
            FullCommand::Operation(command) => self.execute_operation(command).await,
            FullCommand::Development(command) => self.execute_development(command).await,
        }
    }

    async fn execute_development(&self, command: DevelopmentCommand) -> Result<ExitCode, Error> {
        match command {
            DevelopmentCommand::Dependencies { migration } => {
                print_dependencies(&self.catalog, migration.as_deref())?;
                Ok(ExitCode::SUCCESS)
            }
            DevelopmentCommand::Verify { server, checks } => {
                let report = self.verify_catalog(self.catalog.clone(), server.resolve(checks.checks())?).await?;
                println!("{}", printable(&report.to_string()));
                Ok(if report.has_failures() { ExitCode::FAILURE } else { ExitCode::SUCCESS })
            }
            DevelopmentCommand::Squash { action } => self.squash(action).await,
            DevelopmentCommand::Adopt { from, name, location, server } => {
                let layout = location.layout(&self.catalog)?;
                let verification = server.resolve(VerificationChecks::NONE)?;
                let source = capture_schema(&from).await?;
                let verifier = verification.start(self.catalog.clone(), self.hooks.clone()).await?;
                let result = SchemaAdoption::adopt(&verifier, &self.catalog, &layout, &source, &name).await;
                let adopted = shut_down(verifier, result).await?;
                println!("{adopted}");
                Ok(ExitCode::SUCCESS)
            }
            DevelopmentCommand::Generate { from, name, renames, no_renames, allow_table_rewrite, location, server } => {
                let layout = location.layout(&self.catalog)?;
                let verification = server.resolve(VerificationChecks::NONE)?;
                let mut options = SchemaDiffOptions { no_renames, ..Default::default() };
                for rename in &renames {
                    options.renames.push(RenameAnswer::parse(rename).ok_or_else(|| {
                        Error::refused(format!("--rename {rename}: expected [schema.]table.column=new_name"))
                    })?);
                }
                let desired = capture_schema(&from).await?;
                let verifier = verification.start(self.catalog.clone(), self.hooks.clone()).await?;
                let result = async {
                    let mut generation =
                        MigrationGeneration::prepare(&verifier, &self.catalog, &layout, desired).await?;
                    if allow_table_rewrite {
                        generation = generation.allow_table_rewrite();
                    }
                    ask_renames(&generation.rename_questions(), &mut options)?;
                    generation.write(&verifier, &self.catalog, &layout, &name, &options).await
                }
                .await;
                let generated = shut_down(verifier, result).await?;
                println!("{generated}");
                Ok(ExitCode::SUCCESS)
            }
            DevelopmentCommand::Release { action } => self.release(action).await,
        }
    }

    async fn execute_operation(&self, command: OperationCommand) -> Result<ExitCode, Error> {
        match command {
            OperationCommand::Releases => {
                self.print_releases();
                Ok(ExitCode::SUCCESS)
            }
            OperationCommand::Status => self.print_status().await,
            OperationCommand::Check { to } => self.check(to.as_deref()).await,
            OperationCommand::Plan { to } => self.print_plan(to.as_deref()).await,
            OperationCommand::Upgrade { to, maintenance, schema_checks } => {
                let runner = schema_checks.configure(maintenance.configure(self.runner_builder()?)).build()?;
                let outcome = match to {
                    Some(release) => runner.upgrade_to(release).await?,
                    None => runner.upgrade().await?,
                };
                println!("{outcome}");
                Ok(ExitCode::SUCCESS)
            }
            OperationCommand::Downgrade { to, maintenance } => {
                let outcome = self.maintenance_runner(&maintenance)?.downgrade_to(&to).await?;
                println!("{outcome}");
                Ok(ExitCode::SUCCESS)
            }
            OperationCommand::Revert { migrations, maintenance } => {
                let outcome = self.maintenance_runner(&maintenance)?.revert(migrations).await?;
                println!("{outcome}");
                Ok(ExitCode::SUCCESS)
            }
            OperationCommand::Resume { maintenance } => {
                println!("{}", self.maintenance_runner(&maintenance)?.resume().await?);
                Ok(ExitCode::SUCCESS)
            }
            OperationCommand::Abort { maintenance } => {
                println!("{}", self.maintenance_runner(&maintenance)?.abort().await?);
                Ok(ExitCode::SUCCESS)
            }
            OperationCommand::Schema { action } => self.schema(action).await,
            OperationCommand::Stamp { release, server, maintenance } => {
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

    async fn schema(&self, action: SchemaAction) -> Result<ExitCode, Error> {
        match action {
            SchemaAction::Show { release, file, format, output } => {
                let schema = match (release, file) {
                    (Some(release), _) => {
                        let name = self
                            .catalog
                            .find_release(&release)
                            .ok_or_else(|| Error::refused(format!("unknown release `{release}`")))?;
                        let expected = self.catalog.tree().release(name).expected_schema.ok_or_else(|| {
                            Error::refused(format!("{name} has no expected schema (it was cut before sqlx-schema 0.3)"))
                        })?;
                        expected.read().map_err(|error| Error::refused(error.to_string()))?
                    }
                    (None, Some(path)) => {
                        let format = SchemaFormat::of_path(&path)
                            .ok_or_else(|| Error::refused(format!("{}: name a .json or .yaml file", path.display())))?;
                        let text = std::fs::read_to_string(&path).at(&path)?;
                        DatabaseSchema::from_text(format, &text)
                            .map_err(|error| Error::refused(format!("{}: {error}", path.display())))?
                    }
                    (None, None) => {
                        let options = self.runner_builder()?.build()?.connect_options().clone();
                        let mut connection = PgConnection::connect_with(&options).await?;
                        let schema = DatabaseSchema::capture(&mut connection).await;
                        let _ = connection.close().await;
                        schema?
                    }
                };
                let text = schema.to_text(format).map_err(|error| Error::refused(error.to_string()))?;
                match output {
                    Some(path) => {
                        std::fs::write(&path, text).at(&path)?;
                        println!("wrote {}", path.display());
                    }
                    None => print!("{}", printable_text(&text)),
                }
                Ok(ExitCode::SUCCESS)
            }
            SchemaAction::Verify => {
                let verification = self.runner()?.verify_schema().await?;
                println!("{verification}");
                Ok(if verification.has_differences() { ExitCode::FAILURE } else { ExitCode::SUCCESS })
            }
        }
    }

    fn print_releases(&self) {
        println!("{}\n\n{}", self.catalog.tree(), ReachabilityReport::compute(&self.catalog));
    }

    async fn check(&self, expected: Option<&str>) -> Result<ExitCode, Error> {
        let mut builder = self.runner_builder()?;
        if let Some(release) = expected {
            builder = builder.target_release(release);
        }
        let runner = builder.build()?;
        match runner.ensure_ready(StartupPolicy::Require).await {
            Ok(outcome) => {
                for warning in &outcome.warnings {
                    println!("warning: {warning}");
                }
                println!("ready: the database is at {}", runner.target_release());
                Ok(ExitCode::SUCCESS)
            }
            Err(Error::NotReady { target, pending, warnings }) => {
                for warning in &warnings {
                    println!("warning: {warning}");
                }
                eprintln!("error: {}", Error::NotReady { target, pending, warnings: Vec::new() });
                Ok(ExitCode::from(CHECK_PENDING_EXIT_CODE))
            }
            Err(error @ Error::RunInProgress { .. }) => {
                eprintln!("error: {}", printable(&error.to_string()));
                Ok(ExitCode::from(CHECK_IN_PROGRESS_EXIT_CODE))
            }
            Err(error) => Err(error),
        }
    }

    async fn print_status(&self) -> Result<ExitCode, Error> {
        let runner = self.runner()?;
        let status = runner.status().await?;
        println!("{}", printable(&status.to_string()));
        match runner.plan().await {
            Ok(plan) => println!("plan:      {plan}"),
            Err(error) => println!("plan:      {}", printable(&error.to_string())),
        }
        Ok(ExitCode::SUCCESS)
    }

    /// The upgrade plan to `target`; to a release the database is beyond
    /// (the upgrade plan refuses: other line), the downgrade plan instead.
    async fn print_plan(&self, target: Option<&str>) -> Result<ExitCode, Error> {
        let runner = self.runner()?;
        let release = target.map_or_else(|| runner.target_release().to_string(), str::to_owned);
        println!("plan:      {}", runner.plan_change_to(release).await?);
        Ok(ExitCode::SUCCESS)
    }

    async fn squash(&self, action: SquashAction) -> Result<ExitCode, Error> {
        match action {
            SquashAction::Propose { record, location, server } => {
                let layout = location.layout(&self.catalog)?;
                let verification = server.resolve(VerificationChecks::PROPOSAL)?;
                let (mut proposal, draft) = SquashProposal::create(&self.catalog, &layout, &SquashRequest { record })?;
                println!("{draft}");
                println!("wrote {}", proposal.directory().display());
                let report = self.verify_squash(&proposal.executable(&self.catalog)?, verification).await?;
                proposal.record_verification(&report)?;
                println!("{}", printable(&report.to_string()));
                if report.has_failures() {
                    println!("\nthe proposal is not equivalent; edit it and run `squash accept`, or reject it");
                    return Ok(ExitCode::FAILURE);
                }
                println!("\nreview the proposal, then run `squash accept` or `squash reject`");
                Ok(ExitCode::SUCCESS)
            }
            SquashAction::Accept { location, server } => {
                let layout = location.layout(&self.catalog)?;
                let mut proposal = SquashProposal::read(&layout)?;
                let verification = server.resolve(VerificationChecks::PROPOSAL)?;
                let executable = proposal.executable(&self.catalog)?;
                let report = self.verify_squash(&executable, verification).await?;
                println!("{}", printable(&report.to_string()));
                if report.has_failures() {
                    proposal.record_verification(&report)?;
                    eprintln!(
                        "error: the proposal is not equivalent to the development migrations; nothing was changed"
                    );
                    return Ok(ExitCode::FAILURE);
                }
                let accepted = proposal.accept(&self.catalog, &VerifiedSquash { executable, report })?;
                println!("\n{accepted}");
                println!("rebuild to use it");
                if let Some(leftover) = &accepted.leftover {
                    eprintln!("warning: {leftover}");
                }
                Ok(ExitCode::SUCCESS)
            }
            SquashAction::Reject { location } => {
                let layout = location.layout(&self.catalog)?;
                SquashProposal::reject(&layout)?;
                println!("rejected the squash proposal");
                Ok(ExitCode::SUCCESS)
            }
        }
    }

    async fn release(&self, action: ReleaseAction) -> Result<ExitCode, Error> {
        // Only proposing and accepting a selection use the dependency graph.
        let graph = || DependencyGraph::for_catalog(&self.catalog);
        match action {
            ReleaseAction::Retire { into, retire, record, location, server } => {
                let layout = location.layout(&self.catalog)?;
                let verification = server.resolve(VerificationChecks::PROPOSAL)?;
                let request = RetireRequest { into: into.clone(), retire, record };
                let retirement = ReleaseRetirement::plan(&self.catalog, &layout, &request)?;
                let report = self.verify_squash(retirement.executable(), verification).await?;
                println!("{}", printable(&report.to_string()));
                if report.has_failures() {
                    eprintln!(
                        "error: the baseline does not give the same schema and data as the history up to {into}; nothing was changed"
                    );
                    return Ok(ExitCode::FAILURE);
                }
                let retired = retirement.apply(&self.catalog, report.built_schema("squash"))?;
                println!("\n{retired}");
                println!("rebuild to use it; databases before {into} must upgrade with an older build first");
                Ok(ExitCode::SUCCESS)
            }
            ReleaseAction::Cut { release_name, squash_records, location, server } => {
                let layout = location.layout(&self.catalog)?;
                let verification = server.resolve(VerificationChecks::PROPOSAL)?;
                // Checked before the long verification, and again after it.
                ReleaseCut::plan(&self.catalog, &layout, &release_name, squash_records)?;
                let report = self.verify_catalog(self.catalog.clone(), verification).await?;
                println!("{}", printable(&report.to_string()));
                if report.has_failures() {
                    eprintln!("error: the build fails verification; {release_name} was not cut");
                    return Ok(ExitCode::FAILURE);
                }
                let Some(built) = report.built_schema(DEVELOPMENT_RELEASE) else {
                    return Err(Error::Verification("the development migrations were not built".to_owned()));
                };
                let cut = ReleaseCut::plan(&self.catalog, &layout, &release_name, squash_records)?.apply(built)?;
                println!("\n{cut}");
                println!("rebuild to use it; branch for {release_name} from this commit");
                Ok(ExitCode::SUCCESS)
            }
            ReleaseAction::Propose { release_name, parent, migrations, location, server } => {
                let layout = location.layout(&self.catalog)?;
                let request = SelectionRequest { release_name: release_name.clone(), parent, migrations };
                let verification = server.resolve_if_given(VerificationChecks::PROPOSAL)?;
                let graph = graph();
                let (mut proposal, plan) = SelectionProposal::create(&self.catalog, &graph, &layout, &request)?;
                println!("{plan}");
                println!("wrote {}", proposal.directory().display());
                if let Some(verification) = verification {
                    let report = self.verify_selection(&proposal, &graph, verification).await?.report;
                    proposal.record_verification(&report)?;
                    println!("{}", printable(&report.to_string()));
                    if report.has_failures() {
                        println!(
                            "\nthe resulting release tree fails verification; reject the proposal or fix the migrations"
                        );
                        return Ok(ExitCode::FAILURE);
                    }
                } else {
                    println!("not verified on a database (give --scratch-server to do so)");
                }
                println!(
                    "\nreview the proposal, then run `release accept {release_name}` or `release reject {release_name}`"
                );
                Ok(ExitCode::SUCCESS)
            }
            ReleaseAction::Accept { release_name, location, server } => {
                let graph = graph();
                let layout = location.layout(&self.catalog)?;
                let mut proposal = SelectionProposal::read(&layout, &release_name)?;
                let verified = if let Some(verification) = server.resolve_if_given(VerificationChecks::PROPOSAL)? {
                    let verified = self.verify_selection(&proposal, &graph, verification).await?;
                    println!("{}", printable(&verified.report.to_string()));
                    if verified.report.has_failures() {
                        proposal.record_verification(&verified.report)?;
                        eprintln!("error: the proposal for {release_name} fails verification; nothing was changed");
                        return Ok(ExitCode::FAILURE);
                    }
                    Some(verified)
                } else {
                    None
                };
                let accepted = proposal.accept(&self.catalog, &graph, verified.as_ref())?;
                println!("\n{accepted}");
                if let Some(leftover) = &accepted.leftover {
                    eprintln!("warning: {leftover}");
                }
                println!("rebuild to use it");
                Ok(ExitCode::SUCCESS)
            }
            ReleaseAction::Reject { release_name, location } => {
                let layout = location.layout(&self.catalog)?;
                SelectionProposal::reject(&layout, &release_name)?;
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
    ) -> Result<VerifiedSelection, Error> {
        let catalog = Arc::new(proposal.resulting_catalog(&self.catalog, graph)?);
        let report = self.verify_catalog(catalog.clone(), verification).await?;
        Ok(VerifiedSelection { catalog, report })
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

/// The schema of the database at `url`, read without changing anything.
async fn capture_schema(url: &str) -> Result<DatabaseSchema, Error> {
    let mut connection = PgConnection::connect_with(&PgConnectOptions::from_str(url)?).await?;
    let schema = DatabaseSchema::capture(&mut connection).await;
    let _ = connection.close().await;
    Ok(schema?)
}

/// Ask on the terminal about each rename question no option answered.
/// Without a terminal nothing is asked: generating then refuses and names
/// the options that answer.
fn ask_renames(questions: &[RenameQuestion], options: &mut SchemaDiffOptions) -> Result<(), Error> {
    use std::io::{BufRead, IsTerminal, Write};
    if options.no_renames || !std::io::stdin().is_terminal() {
        return Ok(());
    }
    let stdin = std::io::stdin();
    for question in questions {
        if options.renames.iter().any(|answer| question.is_answered_by(answer)) {
            continue;
        }
        loop {
            print!(
                "{}
  the new name, or Enter if it was not renamed: ",
                printable(&question.to_string())
            );
            std::io::stdout().flush().map_err(|error| Error::refused(error.to_string()))?;
            let mut line = String::new();
            if stdin.lock().read_line(&mut line).map_err(|error| Error::refused(error.to_string()))? == 0 {
                return Ok(()); // End of input: left unanswered.
            }
            let answer = line.trim();
            if answer.is_empty() || question.candidates.iter().any(|candidate| candidate.name == answer) {
                options.renames.push(RenameAnswer {
                    dropped: question.subject(),
                    renamed_to: (!answer.is_empty()).then(|| answer.to_owned()),
                });
                break;
            }
            println!("  `{}` is not one of the added names", printable(answer));
        }
    }
    Ok(())
}

/// `text` with control characters escaped, except line breaks and tabs
/// (SQL and files keep their layout; names read from a database cannot
/// steer the terminal).
fn printable_text(text: &str) -> String {
    text.split('\t').map(printable).collect::<Vec<_>>().join("\t")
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

/// The `dependencies` command: every migration (or one) in release order
/// with what it needs and why, then the statements to review by hand.
fn print_dependencies(catalog: &MigrationCatalog, only: Option<&str>) -> Result<(), Error> {
    let migrations: Vec<MigrationId> = match only {
        Some(text) => {
            vec![catalog.find_migration(text).ok_or_else(|| Error::refused(format!("unknown migration `{text}`")))?.id]
        }
        None => catalog.migrations().iter().map(|migration| migration.id).collect(),
    };
    println!("{}", DependencyGraph::for_catalog(catalog).describe(&migrations));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::time::Duration;

    use super::*;

    fn command_line() -> MigrationCli {
        MigrationCli::new(Arc::new(crate::plan::tests::scenario_catalog()))
            .connect_options(PgConnectOptions::from_str("postgres://admin:hunter2@db.example/app").unwrap())
            .runner_options(RunnerOptions { lock_timeout: Some(Duration::from_secs(10)), ..Default::default() })
    }

    /// The runner `upgrade` would use, given these arguments.
    fn upgrade_runner(cli: &MigrationCli, arguments: &[&str]) -> Runner {
        let parsed = cli.parse(arguments.iter().copied()).unwrap();
        let FullCommand::Operation(OperationCommand::Upgrade { maintenance, .. }) = parsed.command else {
            panic!("not an upgrade");
        };
        let execution = CommandExecution {
            catalog: cli.catalog.clone(),
            hooks: Arc::new(NoVerificationHooks),
            database_url: parsed.database_url,
            connect_options: cli.connect_options.clone(),
            runner_options: cli.runner_options.clone(),
        };
        execution.maintenance_runner(&maintenance).unwrap()
    }

    #[test]
    fn flags_override_the_programs_runner_options_only_when_given() {
        let cli = command_line();
        let configured = format!("{:?}", upgrade_runner(&cli, &["controller", "upgrade"]));
        assert!(configured.contains("lock_timeout: Some(10s)"), "{configured}");
        let overridden = format!("{:?}", upgrade_runner(&cli, &["controller", "upgrade", "--lock-timeout", "3"]));
        assert!(overridden.contains("lock_timeout: Some(3s)"), "{overridden}");
        let unlimited = format!("{:?}", upgrade_runner(&cli, &["controller", "upgrade", "--lock-timeout", "0"]));
        assert!(unlimited.contains("lock_timeout: None"), "{unlimited}");
    }

    #[test]
    fn debug_output_never_contains_the_password() {
        let debug = format!("{:?}", command_line());
        assert!(debug.contains("admin@db.example:5432/app") && !debug.contains("hunter2"), "{debug}");
    }
}
