//! Command line scenarios: run the built `example-migrations` binary, as an
//! operator would, against a real PostgreSQL server (see `support`), and
//! check its output and exit codes.

mod squash_support;
mod support;

use std::fs;
use std::process::{Command, Output};

use sqlx_schema::sqlx::ConnectOptions;
use sqlx_schema::verify::VerificationOptions;
use sqlx_schema::{Direction, FaultInjector, FaultPoint, MigrationId};
use squash_support::MigrationsCopy;
use support::{TestDatabase, TestServer};

const NORMALIZE_NAMES: MigrationId = MigrationId::new("0005_normalize_names");

/// Exit code of a command that ran and failed (`ExitCode::FAILURE`).
const COMMAND_FAILED: i32 = 1;
/// Exit code clap uses for invalid arguments.
const INVALID_ARGUMENTS: i32 = 2;
/// Exit code of `check` when migrations are pending.
const MIGRATIONS_PENDING: i32 = sqlx_schema::cli::CHECK_PENDING_EXIT_CODE as i32;

/// One finished run of the `example-migrations` binary.
struct CommandRun {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

impl CommandRun {
    /// Run the binary with `arguments`, connected to `database` when given.
    /// `DATABASE_URL` from the environment is never inherited, so a database
    /// command without `database` sees no database at all.
    fn new(database: Option<&TestDatabase>, arguments: &[&str]) -> CommandRun {
        let mut command = Command::new(env!("CARGO_BIN_EXE_example-migrations"));
        command.args(arguments).env_remove("DATABASE_URL").env_remove("SQLX_SCHEMA_SCRATCH_SERVER_URL");
        if let Some(database) = database {
            command.env("DATABASE_URL", database.connect_options().to_url_lossy().as_str());
        }
        let Output { status, stdout, stderr } = command.output().expect("the example binary runs");
        CommandRun {
            exit_code: status.code().expect("the example binary exits normally"),
            stdout: String::from_utf8(stdout).unwrap(),
            stderr: String::from_utf8(stderr).unwrap(),
        }
    }

    /// Run another of the example's programs, which read their database from
    /// `EXAMPLE_DATABASE_URL`; `DATABASE_URL` is set too, to show they ignore it.
    fn program(binary: &str, database: &TestDatabase, arguments: &[&str]) -> CommandRun {
        let url = database.connect_options().to_url_lossy().to_string();
        let Output { status, stdout, stderr } = Command::new(binary)
            .args(arguments)
            .env("EXAMPLE_DATABASE_URL", &url)
            .env("DATABASE_URL", "postgres://nobody@invalid.invalid/nothing")
            .output()
            .expect("the example program runs");
        CommandRun {
            exit_code: status.code().expect("the example program exits normally"),
            stdout: String::from_utf8(stdout).unwrap(),
            stderr: String::from_utf8(stderr).unwrap(),
        }
    }

    /// Assert the run succeeded and printed nothing to stderr; returns stdout.
    fn succeeded(self) -> String {
        assert_eq!(self.exit_code, 0, "command failed:\nstdout:\n{}\nstderr:\n{}", self.stdout, self.stderr);
        assert_eq!(self.stderr, "", "a successful command should not write to stderr");
        self.stdout
    }

    /// Assert the run exited with `exit_code`; returns stderr.
    fn failed_with(self, exit_code: i32) -> String {
        assert_eq!(
            self.exit_code, exit_code,
            "unexpected exit code:\nstdout:\n{}\nstderr:\n{}",
            self.stdout, self.stderr
        );
        self.stderr
    }
}

/// Run the binary against `database` and require success; returns stdout.
fn run(database: &TestDatabase, arguments: &[&str]) -> String {
    CommandRun::new(Some(database), arguments).succeeded()
}

/// The value printed after `label` (e.g. `release:`) in `status` output.
fn status_line<'output>(status: &'output str, label: &str) -> &'output str {
    status
        .lines()
        .find_map(|line| line.strip_prefix(label))
        .unwrap_or_else(|| panic!("no `{label}` line in:\n{status}"))
        .trim()
}

#[test]
fn releases_needs_no_database() {
    let output = CommandRun::new(None, &["releases"]).succeeded();
    assert!(output.starts_with("releases (main head: R3):\n"), "{output}");
    assert!(output.contains("  development (unreleased)  parent R3  migrations: 0010_add_phone"), "{output}");
    assert!(output.contains("\npossible upgrades:\n"), "{output}");
    assert!(output.contains("  R2p1 -> R3: 0009_display_name_index\n"), "{output}");
}

#[test]
fn invalid_arguments_exit_with_usage() {
    let no_command = CommandRun::new(None, &[]).failed_with(INVALID_ARGUMENTS);
    assert!(no_command.contains("Usage:"), "{no_command}");

    let unknown = CommandRun::new(None, &["sideways"]).failed_with(INVALID_ARGUMENTS);
    assert!(unknown.contains("unrecognized subcommand 'sideways'"), "{unknown}");

    let missing = CommandRun::new(None, &["revert"]).failed_with(INVALID_ARGUMENTS);
    assert!(missing.contains("--migrations <MIGRATIONS>"), "{missing}");

    let not_a_number = CommandRun::new(None, &["revert", "--migrations", "two"]).failed_with(INVALID_ARGUMENTS);
    assert!(not_a_number.contains("invalid value 'two'"), "{not_a_number}");

    let unknown_flag = CommandRun::new(None, &["upgrade", "--force"]).failed_with(INVALID_ARGUMENTS);
    assert!(unknown_flag.contains("unexpected argument '--force'"), "{unknown_flag}");
}

#[test]
fn database_commands_need_a_database_url() {
    for arguments in
        [&["status"][..], &["check"], &["plan"], &["upgrade"], &["revert", "--migrations", "1"], &["abort"]]
    {
        let stderr = CommandRun::new(None, arguments).failed_with(COMMAND_FAILED);
        assert_eq!(stderr, "error: set --database-url or DATABASE_URL\n", "{arguments:?}");
    }
}

#[test]
fn help_never_shows_passwords_from_the_environment() {
    for arguments in [&["--help"][..], &["status", "--help"], &["verify", "--help"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_example-migrations"))
            .args(arguments)
            .env("DATABASE_URL", "postgres://user:database-secret@localhost/app")
            .env("SQLX_SCHEMA_SCRATCH_SERVER_URL", "postgres://user:scratch-secret@localhost/postgres")
            .output()
            .unwrap();
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(help.contains("DATABASE_URL"), "{arguments:?}: {help}");
        assert!(!help.contains("secret"), "{arguments:?}: {help}");
    }
}

#[test]
fn verify_needs_a_scratch_server() {
    let stderr = CommandRun::new(None, &["verify"]).failed_with(COMMAND_FAILED);
    assert_eq!(
        stderr,
        "error: give --scratch-server <url> (or SQLX_SCHEMA_SCRATCH_SERVER_URL): a server where scratch databases may be created\n"
    );
    // The embedded PostgreSQL is for tests only: the command line has no option for it.
    let stderr = CommandRun::new(None, &["verify", "--embedded"]).failed_with(2);
    assert!(stderr.contains("unexpected argument '--embedded'"), "{stderr}");
    // A file that cannot be read is named in the error.
    let missing = std::env::temp_dir().join("sqlx_schema_no_such_setup.sql");
    let stderr = CommandRun::new(
        None,
        &["verify", "--scratch-server", "postgres://localhost/postgres", "--scratch-setup", missing.to_str().unwrap()],
    )
    .failed_with(COMMAND_FAILED);
    assert!(stderr.starts_with(&format!("error: {}: ", missing.display())), "{stderr}");
}

#[tokio::test]
async fn plan_upgrade_status_and_revert() {
    let database = TestDatabase::create("cli_upgrade").await;

    let status = run(&database, &["status"]);
    assert_eq!(status_line(&status, "release:"), "empty (no migrations applied)");
    assert_eq!(status_line(&status, "half-done:"), "-");

    let plan = run(&database, &["plan", "--to", "R1p1"]);
    assert_eq!(plan, "plan:      to R1p1: 0001_create_person, 0002_add_email\n");

    assert_eq!(run(&database, &["upgrade", "--to", "R1"]), "applied: 0001_create_person\n");
    assert_eq!(run(&database, &["upgrade", "--to", "R1"]), "nothing to do\n");
    assert_eq!(run(&database, &["plan", "--to", "R1"]), "plan:      nothing to do for R1\n");
    assert_eq!(run(&database, &["upgrade", "--to", "R1p2"]), "applied: 0002_add_email, 0003_email_index\n");

    let status = run(&database, &["status"]);
    assert_eq!(status_line(&status, "release:"), "R1p2");
    assert_eq!(status_line(&status, "applied:"), "0001_create_person, 0002_add_email, 0003_email_index");
    assert!(status_line(&status, "plan:").starts_with("to development: 0004_split_name, "), "{status}");

    assert_eq!(run(&database, &["revert", "--migrations", "1"]), "reverted: 0003_email_index\n");
    assert_eq!(status_line(&run(&database, &["status"]), "release:"), "R1p1");

    // `--database-url` works as well as `DATABASE_URL`.
    let url = database.connect_options().to_url_lossy().to_string();
    let plan = CommandRun::new(None, &["plan", "--to", "R1p2", "--database-url", &url]).succeeded();
    assert_eq!(plan, "plan:      to R1p2: 0003_email_index\n");

    let unknown = CommandRun::new(Some(&database), &["upgrade", "--to", "R9"]).failed_with(COMMAND_FAILED);
    assert!(unknown.starts_with("error: ") && unknown.contains("R9"), "{unknown}");
    assert_eq!(status_line(&run(&database, &["status"]), "release:"), "R1p1");
}

#[tokio::test]
async fn check_reports_ready_pending_or_unusable() {
    let database = TestDatabase::create("cli_check").await;

    let pending = CommandRun::new(Some(&database), &["check"]).failed_with(MIGRATIONS_PENDING);
    assert!(
        pending.starts_with("error: the database is not at release development: 10 migration(s) pending"),
        "{pending}"
    );

    run(&database, &["upgrade", "--to", "R1p1"]);
    assert_eq!(run(&database, &["check", "--to", "R1p1"]), "ready: the database is at R1p1\n");
    CommandRun::new(Some(&database), &["check"]).failed_with(MIGRATIONS_PENDING);

    let unknown = CommandRun::new(Some(&database), &["check", "--to", "R9"]).failed_with(COMMAND_FAILED);
    assert_eq!(unknown, "error: unknown release `R9`\n");

    // A development database is past R3: upgrading cannot fix it.
    run(&database, &["upgrade"]);
    let ahead = CommandRun::new(Some(&database), &["check", "--to", "R3"]).failed_with(COMMAND_FAILED);
    assert!(ahead.contains("past release R3") && ahead.contains("use a build of a newer release"), "{ahead}");
    assert_eq!(run(&database, &["check"]), "ready: the database is at development\n");
}

#[tokio::test]
async fn downgrade_and_plan_to_an_earlier_release() {
    let database = TestDatabase::create("cli_downgrade").await;
    run(&database, &["upgrade", "--to", "development"]);

    assert_eq!(run(&database, &["plan", "--to", "R3"]), "plan:      down to R3: 0011_phone_index, 0010_add_phone\n");
    assert_eq!(run(&database, &["downgrade", "--to", "R3"]), "reverted: 0011_phone_index, 0010_add_phone\n");
    assert_eq!(run(&database, &["downgrade", "--to", "R3"]), "nothing to do\n");

    let irreversible = CommandRun::new(Some(&database), &["downgrade", "--to", "R2"]).failed_with(COMMAND_FAILED);
    assert!(irreversible.contains("0008_lowercase_email, which cannot be reverted"), "{irreversible}");
    // plan says why the downgrade is refused, not that an upgrade is impossible.
    let plan = CommandRun::new(Some(&database), &["plan", "--to", "R2"]).failed_with(COMMAND_FAILED);
    assert!(plan.contains("which cannot be reverted"), "{plan}");
    // Another line is neither an upgrade nor a downgrade.
    let other_line = CommandRun::new(Some(&database), &["plan", "--to", "R1p3"]).failed_with(COMMAND_FAILED);
    assert!(other_line.contains("not part of release R1p3"), "{other_line}");
}

#[tokio::test]
async fn controller_migrates_and_server_checks() {
    const CONTROLLER: &str = env!("CARGO_BIN_EXE_example-controller");
    const SERVER: &str = env!("CARGO_BIN_EXE_example-server");
    let database = TestDatabase::create("cli_controller").await;

    let refused = CommandRun::program(SERVER, &database, &[]).failed_with(COMMAND_FAILED);
    assert!(refused.starts_with("error: the database is not at release development"), "{refused}");

    // Both target everything the build contains (here with development migrations, as in a lab).
    let started = CommandRun::program(CONTROLLER, &database, &["start"]).succeeded();
    assert!(started.ends_with("database ready at development; starting servers\n"), "{started}");
    assert_eq!(CommandRun::program(SERVER, &database, &[]).succeeded(), "database at development; serving\n");

    // The controller's own database, operations only.
    let status = CommandRun::program(CONTROLLER, &database, &["migrations", "status"]).succeeded();
    assert_eq!(status_line(&status, "release:"), "development");
    let help = CommandRun::program(CONTROLLER, &database, &["migrations", "--help"]).succeeded();
    assert!(help.contains("Usage: example-controller migrations <COMMAND>"), "{help}");
    assert!(help.contains("downgrade") && !help.contains("squash") && !help.contains("--database-url"), "{help}");
    let check_help = CommandRun::program(CONTROLLER, &database, &["migrations", "check", "--help"]).succeeded();
    assert!(check_help.contains("default: the release this build expects"), "{check_help}");
    let verify = CommandRun::program(CONTROLLER, &database, &["migrations", "verify"]).failed_with(INVALID_ARGUMENTS);
    assert!(verify.contains("unrecognized subcommand 'verify'"), "{verify}");
    let elsewhere =
        CommandRun::program(CONTROLLER, &database, &["migrations", "status", "--database-url", "postgres://x/y"])
            .failed_with(INVALID_ARGUMENTS);
    assert_eq!(elsewhere, "error: this program chooses the database; --database-url is not accepted\n");
}

#[tokio::test]
async fn half_done_migration_refuses_upgrade_until_aborted() {
    let database = TestDatabase::create("cli_half_done").await;
    run(&database, &["upgrade", "--to", "R1"]);
    database.seed("R1").await;
    run(&database, &["upgrade", "--to", "R1p2"]);

    // Crash the batched migration after its first batch: it is left half-done.
    let crashing =
        database.runner_with_fault(FaultInjector::fail_at(NORMALIZE_NAMES, Direction::Up, FaultPoint::AfterBatch(1)));
    assert!(crashing.upgrade_to("R2").await.is_err());

    let status = run(&database, &["status"]);
    let half_done = status_line(&status, "half-done:");
    assert!(half_done.contains("0005_normalize_names"), "{status}");
    assert!(half_done.contains("can resume: true"), "{status}");

    for arguments in [&["upgrade"][..], &["revert", "--migrations", "1"]] {
        let stderr = CommandRun::new(Some(&database), arguments).failed_with(COMMAND_FAILED);
        assert!(
            stderr.starts_with("error: ") && stderr.ends_with("is half-done; run resume or abort first\n"),
            "{stderr}"
        );
        assert!(stderr.contains("0005_normalize_names"), "{stderr}");
    }

    assert_eq!(run(&database, &["abort"]), "aborted: 0005_normalize_names\n");
    assert_eq!(status_line(&run(&database, &["status"]), "half-done:"), "-");
    let nothing = CommandRun::new(Some(&database), &["abort"]).failed_with(COMMAND_FAILED);
    assert_eq!(nothing, "error: no migration is half-done; there is nothing to resume or abort\n");

    assert!(run(&database, &["upgrade"]).starts_with("applied: 0005_normalize_names, "));
    assert_eq!(status_line(&run(&database, &["status"]), "release:"), "development");
}

#[tokio::test]
async fn other_sessions_are_refused_unless_disconnected() {
    let database = TestDatabase::create("cli_sessions").await;
    let application = database.connect().await;

    let stderr = CommandRun::new(Some(&database), &["upgrade", "--to", "R1"]).failed_with(COMMAND_FAILED);
    assert!(stderr.contains("other session(s)"), "{stderr}");
    assert_eq!(status_line(&run(&database, &["status"]), "release:"), "empty (no migrations applied)");

    assert_eq!(
        run(&database, &["upgrade", "--to", "R1", "--disconnect-other-sessions"]),
        "applied: 0001_create_person\n"
    );
    drop(application);
}

// ----- squash proposals ------------------------------------------------------

/// Run a `squash` command against `copy`, with scratch databases on `server`.
struct SquashCommands {
    copy: MigrationsCopy,
    scratch_arguments: Vec<String>,
}

impl SquashCommands {
    async fn new(name: &str, server: &TestServer) -> SquashCommands {
        let copy = MigrationsCopy::new(name);
        let mut scratch_arguments =
            vec!["--scratch-server".to_owned(), server.administration().to_url_lossy().to_string()];
        if let Some(setup_sql) = server.verification_options(VerificationOptions::default()).await.scratch_setup_sql {
            let setup_file = copy.path().join("scratch_setup.sql");
            fs::write(&setup_file, setup_sql).unwrap();
            scratch_arguments.extend(["--scratch-setup".to_owned(), setup_file.to_str().unwrap().to_owned()]);
        }
        SquashCommands { copy, scratch_arguments }
    }

    fn run(&self, action: &[&str], with_server: bool) -> CommandRun {
        let mut arguments = vec!["squash"];
        arguments.extend_from_slice(action);
        arguments.extend(["--source-directory", self.copy.argument()]);
        if with_server {
            arguments.extend(self.scratch_arguments.iter().map(String::as_str));
        }
        CommandRun::new(None, &arguments)
    }

    /// Run any command against the copy, e.g. `release cut`.
    fn run_command(&self, arguments: &[&str], with_server: bool) -> CommandRun {
        let mut all = arguments.to_vec();
        all.extend(["--source-directory", self.copy.argument()]);
        if with_server {
            all.extend(self.scratch_arguments.iter().map(String::as_str));
        }
        CommandRun::new(None, &all)
    }

    fn propose(&self) -> CommandRun {
        self.run(&["propose"], true)
    }

    fn proposal_file(&self) -> String {
        fs::read_to_string(self.copy.proposals_folder().join("development/squash.toml")).unwrap()
    }
}

#[tokio::test]
async fn squash_propose_then_reject() {
    let server = TestServer::start().await;
    let squash = SquashCommands::new("cli_squash_reject", &server).await;

    let proposed = squash.propose().succeeded();
    assert!(
        proposed.starts_with(&format!(
            "migration set: {}\nmerged 0010_squashed from 0010_add_phone, 0011_phone_index\nwrote ",
            squash.copy.argument()
        )),
        "{proposed}"
    );
    assert!(proposed.contains("0 failed"), "{proposed}");
    assert!(proposed.ends_with("review the proposal, then run `squash accept` or `squash reject`\n"), "{proposed}");
    let proposal = squash.proposal_file();
    assert!(proposal.contains("[verification]\npassed = true"), "{proposal}");
    assert!(squash.copy.proposals_folder().join("development/0010_squashed/up.pre.sql").exists());

    let again = squash.propose().failed_with(COMMAND_FAILED);
    assert!(again.ends_with("already exists; accept or reject that proposal first\n"), "{again}");

    assert_eq!(
        squash.run(&["reject"], false).succeeded(),
        format!("migration set: {}\nrejected the squash proposal\n", squash.copy.argument())
    );
    assert!(!squash.copy.proposals_folder().exists());
    let missing = squash.run(&["reject"], false).failed_with(COMMAND_FAILED);
    assert!(missing.starts_with("error: no squash proposal"), "{missing}");
}

#[tokio::test]
async fn squash_accept_replaces_the_development_migrations() {
    let server = TestServer::start().await;
    let squash = SquashCommands::new("cli_squash_accept", &server).await;
    squash.propose().succeeded();

    let accepted = squash.run(&["accept"], true).succeeded();
    assert!(
        accepted.contains(
            "\ndevelopment migrations squashed\nadded:   0010_squashed\n\
             removed: 0010_add_phone, 0011_phone_index (recorded with their ids)\nrebuild to use it\n"
        ),
        "{accepted}"
    );

    let settings = squash.copy.settings_text();
    assert!(settings.contains("[squashed]\n0010_squashed = { replaced = { 0010_add_phone = \""), "{settings}");
    assert!(settings.contains("[development]\nparent = \"R3\""), "development stays on R3:\n{settings}");
    assert!(squash.copy.development_folder().join("0010_squashed/down.pre.sql").exists());
    assert!(!squash.copy.development_folder().join("0010_add_phone").exists());
    assert!(!squash.copy.proposals_folder().exists());
    let after = squash.copy.catalog();
    let development: Vec<&str> =
        after.tree().release(after.tree().development()).migrations.iter().map(|id| id.as_str()).collect();
    assert_eq!(development, ["0010_squashed"]);
}

#[tokio::test]
async fn squash_accept_refuses_a_proposal_that_is_not_equivalent() {
    let server = TestServer::start().await;
    let squash = SquashCommands::new("cli_squash_not_equivalent", &server).await;
    squash.propose().succeeded();
    let up = squash.copy.proposals_folder().join("development/0010_squashed/up.pre.sql");
    fs::write(&up, fs::read_to_string(&up).unwrap().replace("(phone)", "(phone, rid)")).unwrap();
    let settings_before = squash.copy.settings_text();

    let stderr = squash.run(&["accept"], true).failed_with(COMMAND_FAILED);
    assert_eq!(stderr, "error: the proposal is not equivalent to the development migrations; nothing was changed\n");
    assert_eq!(squash.copy.settings_text(), settings_before);
    assert!(squash.copy.development_folder().join("0011_phone_index").exists());
    assert!(squash.proposal_file().contains("[verification]\npassed = false"));
}

#[tokio::test]
async fn release_cut_verifies_and_moves_development_into_the_release() {
    let server = TestServer::start().await;
    let commands = SquashCommands::new("cli_release_cut", &server).await;
    let no_server = commands.run_command(&["release", "cut", "R4"], false).failed_with(COMMAND_FAILED);
    assert!(no_server.ends_with("error: give --scratch-server <url> (or SQLX_SCHEMA_SCRATCH_SERVER_URL): a server where scratch databases may be created\n"), "{no_server}");
    let taken = commands.run_command(&["release", "cut", "R3"], true).failed_with(COMMAND_FAILED);
    assert!(taken.ends_with("error: release R3 already exists\n"), "{taken}");

    let cut = commands.run_command(&["release", "cut", "R4"], true).succeeded();
    assert!(cut.contains("0 failed"), "{cut}");
    assert!(
        cut.ends_with(
            "release R4 cut (on R3) with 0010_add_phone, 0011_phone_index; \
             expected schema: migrations/rel/R4/schema.json\n\
             rebuild to use it; branch for R4 from this commit\n"
        ),
        "{cut}"
    );
    assert!(commands.copy.release_folder("R4").join("0011_phone_index").is_dir());
    assert!(commands.copy.release_folder("R4").join("schema.json").is_file());
    assert_eq!(commands.copy.catalog().tree().main_head().as_str(), "R4");
}

#[test]
fn squash_arguments_and_default_directory() {
    let no_action = CommandRun::new(None, &["squash"]).failed_with(INVALID_ARGUMENTS);
    assert!(
        no_action.contains("propose") && no_action.contains("accept") && no_action.contains("reject"),
        "{no_action}"
    );
    let bad_record = CommandRun::new(None, &["squash", "propose", "--record", "all"]).failed_with(INVALID_ARGUMENTS);
    assert!(bad_record.contains("expected hash, hash+ids or none"), "{bad_record}");

    // Without --source-directory the embedded source is used (read only
    // here: there is no proposal to delete).
    let stderr = CommandRun::new(None, &["squash", "reject"]).failed_with(COMMAND_FAILED);
    let source = sqlx_schema_example::EMBEDDED_MIGRATIONS.source.unwrap().layout();
    let expected_path = source.proposals_path().join("development").join("squash.toml").display().to_string();
    assert!(stderr.starts_with("error: no squash proposal") && stderr.contains(&expected_path), "{stderr}");
    let escaping = CommandRun::new(None, &["release", "reject", "../R9"]).failed_with(COMMAND_FAILED);
    assert!(escaping.contains("which is not allowed in folder names"), "{escaping}");
    let device = CommandRun::new(None, &["release", "reject", "nul"]).failed_with(COMMAND_FAILED);
    assert!(device.contains("is a reserved device name on Windows"), "{device}");

    // Server arguments are checked before the proposal is written, so a
    // retry with them is not refused as "already exists".
    let copy = MigrationsCopy::new("cli_squash_without_server");
    let arguments = ["squash", "propose", "--source-directory"];
    let no_server = CommandRun::new(None, &[&arguments[..], &[copy.argument()]].concat()).failed_with(COMMAND_FAILED);
    assert!(no_server.ends_with("error: give --scratch-server <url> (or SQLX_SCHEMA_SCRATCH_SERVER_URL): a server where scratch databases may be created\n"), "{no_server}");
    assert!(!copy.proposals_folder().exists());
}

#[test]
fn dependencies_lists_reasons_and_what_to_review() {
    let output = CommandRun::new(None, &["dependencies"]).succeeded();
    assert!(output.starts_with("0001_create_person\n  needs nothing\n"), "{output}");
    assert!(
        output.contains(
            "0011_phone_index\n  needs 0001_create_person: uses table person\n  \
             needs 0010_add_phone: uses column person.phone\n"
        ),
        "{output}"
    );
    assert!(output.contains("0005_normalize_names\n  needs 0004_split_name: declared: the Rust code"), "{output}");
    assert!(
        output.contains("review by hand (not analysed; declare hidden dependencies in the settings file):\n"),
        "{output}"
    );
    assert!(output.contains("  0006_document_whitespace/Rust code: not analysed"), "{output}");

    let one = CommandRun::new(None, &["dependencies", "--migration", "0010_add_phone"]).succeeded();
    assert_eq!(one, "0010_add_phone\n  needs 0001_create_person: uses table person\n\nevery statement was analysed\n");
    let unknown = CommandRun::new(None, &["dependencies", "--migration", "nope"]).failed_with(COMMAND_FAILED);
    assert_eq!(unknown, "error: unknown migration `nope`\n");
}

#[test]
fn release_propose_accept_and_reject_without_a_database() {
    let copy = MigrationsCopy::new("cli_release");
    let directory = copy.argument().to_owned();
    let run = |arguments: &[&str]| {
        let mut all = arguments.to_vec();
        all.extend(["--source-directory", &directory]);
        CommandRun::new(None, &all)
    };

    let proposed =
        run(&["release", "propose", "--release-name", "R3p1", "--parent", "R3", "--migrations", "0011_phone_index"])
            .succeeded();
    assert!(proposed.starts_with("migration set: "), "{proposed}");
    assert!(proposed.contains("R3p1 on R3 (main-line patch):"), "{proposed}");
    assert!(
        proposed.contains("  0010_add_phone: needed\n      by 0011_phone_index: uses column person.phone"),
        "{proposed}"
    );
    assert!(proposed.contains("not verified on a database"), "{proposed}");

    let accepted = run(&["release", "accept", "R3p1"]).succeeded();
    assert!(accepted.contains("release R3p1 added with 0010_add_phone, 0011_phone_index"), "{accepted}");
    let settings = copy.settings_text();
    assert!(settings.contains("[development]\nparent = \"R3p1\""), "{settings}");
    assert!(copy.release_folder("R3p1").join("0011_phone_index").is_dir());

    // The binary still embeds the old release tree, so it refuses to edit
    // the accepted files any further until it is rebuilt.
    let stale =
        run(&["release", "propose", "--release-name", "R1p4", "--parent", "R1p3", "--migrations", "0010_add_phone"])
            .failed_with(COMMAND_FAILED);
    assert!(stale.contains("differ from this build") && stale.contains("rebuild"), "{stale}");

    // A fresh copy for the backport.
    let copy = MigrationsCopy::new("cli_release_backport");
    let directory = copy.argument().to_owned();
    let run = |arguments: &[&str]| {
        let mut all = arguments.to_vec();
        all.extend(["--source-directory", &directory]);
        CommandRun::new(None, &all)
    };
    let backport =
        run(&["release", "propose", "--release-name", "R1p4", "--parent", "R1p3", "--migrations", "0010_add_phone"])
            .succeeded();
    assert!(backport.contains("0012_add_phone (copy of 0010_add_phone): selected"), "{backport}");
    let rejected = run(&["release", "reject", "R1p4"]).succeeded();
    assert!(rejected.starts_with("migration set: "), "{rejected}");
    assert!(!copy.proposals_folder().exists());
    let no_migrations = CommandRun::new(None, &["release", "propose", "--release-name", "X", "--parent", "R3"])
        .failed_with(INVALID_ARGUMENTS);
    assert!(no_migrations.contains("--migrations"), "{no_migrations}");
}

// ----- schemas -----------------------------------------------------------------

#[tokio::test]
async fn schema_show_prints_the_database_schema_and_verify_says_what_it_compared() {
    let database = TestDatabase::create("cli_schema_show").await;
    run(&database, &["upgrade", "--to", "R3"]);
    let sql = run(&database, &["schema", "show", "--format", "sql"]);
    assert!(sql.contains("CREATE TABLE public.person ("), "{sql}");
    let yaml = run(&database, &["schema", "show", "--format", "yaml"]);
    assert!(yaml.starts_with("format: 1\n"), "{yaml}");

    let no_file = CommandRun::new(Some(&database), &["schema", "show", "--release", "R3"]).failed_with(COMMAND_FAILED);
    assert!(no_file.contains("R3 has no expected schema (it was cut before sqlx-schema 0.3)"), "{no_file}");
    let verify = run(&database, &["schema", "verify"]);
    assert_eq!(verify, "schema not checked: R3 has no expected schema (it was cut before sqlx-schema 0.3)\n");
    let before = run(&database, &["upgrade", "--schema-check-before", "warn"]);
    assert!(
        before.starts_with("warning: before the upgrade: schema not checked: R3 has no expected schema"),
        "{before}"
    );
}

#[tokio::test]
async fn generate_asks_about_renames_and_takes_the_answer_as_an_option() {
    let server = TestServer::start().await;
    let commands = SquashCommands::new("cli_generate", &server).await;
    let changed = server.create_database("cli_generate_changed").await;
    run(&changed, &["upgrade", "--to", "development"]);
    let mut connection = changed.connect().await;
    sqlx_schema::sqlx::raw_sql("ALTER TABLE person RENAME COLUMN phone TO mobile")
        .execute(&mut connection)
        .await
        .unwrap();
    changed.close(connection).await;
    let url = changed.connect_options().to_url_lossy().to_string();

    // Without a terminal nothing is asked: it refuses and names the options.
    let unanswered =
        commands.run_command(&["generate", "--from", &url, "--name", "rename_phone"], true).failed_with(COMMAND_FAILED);
    assert!(unanswered.contains("column public.person.phone was dropped; was it renamed to mobile"), "{unanswered}");
    assert!(unanswered.contains("--rename public.person.phone=<new name>"), "{unanswered}");
    assert!(!commands.copy.development_folder().join("0012_rename_phone").exists());

    let generated = commands
        .run_command(&["generate", "--from", &url, "--name", "rename_phone", "--rename", "person.phone=mobile"], true)
        .succeeded();
    assert!(generated.contains("rename: column public.person.phone -> mobile"), "{generated}");
    assert!(generated.contains("wrote migrations/dev/0012_rename_phone/up.pre.sql"), "{generated}");
    let up = fs::read_to_string(commands.copy.development_folder().join("0012_rename_phone/up.pre.sql")).unwrap();
    assert!(up.ends_with("ALTER TABLE public.person RENAME COLUMN phone TO mobile;\n"), "{up}");
}
