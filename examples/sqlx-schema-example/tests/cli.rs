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

const NORMALIZE_NAMES: MigrationId = MigrationId::new("r2_0002_normalize_names");

/// Exit code of a command that ran and failed (`ExitCode::FAILURE`).
const COMMAND_FAILED: i32 = 1;
/// Exit code clap uses for invalid arguments.
const INVALID_ARGUMENTS: i32 = 2;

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
        command.args(arguments).env_remove("DATABASE_URL");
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
    assert!(output.contains("  development (unreleased)  parent R3  migrations: dev_0001_add_phone"), "{output}");
    assert!(output.contains("\npossible upgrades:\n"), "{output}");
    assert!(output.contains("  R2p1 -> R3: r3_0001_display_name_index\n"), "{output}");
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
    for arguments in [&["status"][..], &["plan"], &["upgrade"], &["revert", "--migrations", "1"], &["abort"]] {
        let stderr = CommandRun::new(None, arguments).failed_with(COMMAND_FAILED);
        assert_eq!(stderr, "error: set --database-url or DATABASE_URL\n", "{arguments:?}");
    }
}

#[test]
fn verify_needs_a_scratch_server() {
    let stderr = CommandRun::new(None, &["verify"]).failed_with(COMMAND_FAILED);
    assert_eq!(stderr, "error: choose --scratch-server <url> or --embedded\n");
}

#[tokio::test]
async fn plan_upgrade_status_and_revert() {
    let database = TestDatabase::create("cli_upgrade").await;

    let status = run(&database, &["status"]);
    assert_eq!(status_line(&status, "release:"), "empty (no migrations applied)");
    assert_eq!(status_line(&status, "half-done:"), "-");

    let plan = run(&database, &["plan", "--to", "R1p1"]);
    assert_eq!(plan, "plan:      to R1p1: r1_0001_create_person, r1p1_0001_add_email\n");

    assert_eq!(run(&database, &["upgrade", "--to", "R1"]), "applied: r1_0001_create_person\n");
    assert_eq!(run(&database, &["upgrade", "--to", "R1"]), "nothing to do\n");
    assert_eq!(run(&database, &["plan", "--to", "R1"]), "plan:      nothing to do for R1\n");
    assert_eq!(run(&database, &["upgrade", "--to", "R1p2"]), "applied: r1p1_0001_add_email, r1p2_0001_email_index\n");

    let status = run(&database, &["status"]);
    assert_eq!(status_line(&status, "release:"), "R1p2");
    assert_eq!(status_line(&status, "applied:"), "r1_0001_create_person, r1p1_0001_add_email, r1p2_0001_email_index");
    assert!(status_line(&status, "plan:").starts_with("to R3: r2_0001_split_name, "), "{status}");

    assert_eq!(run(&database, &["revert", "--migrations", "1"]), "reverted: r1p2_0001_email_index\n");
    assert_eq!(status_line(&run(&database, &["status"]), "release:"), "R1p1");

    // `--database-url` works as well as `DATABASE_URL`.
    let url = database.connect_options().to_url_lossy().to_string();
    let plan = CommandRun::new(None, &["plan", "--to", "R1p2", "--database-url", &url]).succeeded();
    assert_eq!(plan, "plan:      to R1p2: r1p2_0001_email_index\n");

    let unknown = CommandRun::new(Some(&database), &["upgrade", "--to", "R9"]).failed_with(COMMAND_FAILED);
    assert!(unknown.starts_with("error: ") && unknown.contains("R9"), "{unknown}");
    assert_eq!(status_line(&run(&database, &["status"]), "release:"), "R1p1");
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
    assert!(crashing.upgrade(Some("R2")).await.is_err());

    let status = run(&database, &["status"]);
    let half_done = status_line(&status, "half-done:");
    assert!(half_done.contains("r2_0002_normalize_names"), "{status}");
    assert!(half_done.contains("can resume: true"), "{status}");

    for arguments in [&["upgrade"][..], &["revert", "--migrations", "1"]] {
        let stderr = CommandRun::new(Some(&database), arguments).failed_with(COMMAND_FAILED);
        assert!(
            stderr.starts_with("error: ") && stderr.ends_with("is half-done; run resume or abort first\n"),
            "{stderr}"
        );
        assert!(stderr.contains("r2_0002_normalize_names"), "{stderr}");
    }

    assert!(run(&database, &["abort"]).starts_with("aborted "));
    assert_eq!(status_line(&run(&database, &["status"]), "half-done:"), "-");
    let nothing = CommandRun::new(Some(&database), &["abort"]).failed_with(COMMAND_FAILED);
    assert_eq!(nothing, "error: nothing to abort\n");

    assert!(run(&database, &["upgrade"]).starts_with("applied: r2_0002_normalize_names, "));
    assert_eq!(status_line(&run(&database, &["status"]), "release:"), "R3");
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
        "applied: r1_0001_create_person\n"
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
            let setup_file = copy.path().parent().unwrap().join("scratch_setup.sql");
            fs::write(&setup_file, setup_sql).unwrap();
            scratch_arguments.extend(["--scratch-setup".to_owned(), setup_file.to_str().unwrap().to_owned()]);
        }
        SquashCommands { copy, scratch_arguments }
    }

    fn run(&self, action: &[&str], with_server: bool) -> CommandRun {
        let mut arguments = vec!["squash"];
        arguments.extend_from_slice(action);
        arguments.extend(["--migrations-directory", self.copy.argument()]);
        if with_server {
            arguments.extend(self.scratch_arguments.iter().map(String::as_str));
        }
        CommandRun::new(None, &arguments)
    }

    fn propose(&self) -> CommandRun {
        self.run(&["propose", "--release-name", "R4", "--migration-prefix", "r4"], true)
    }

    fn proposal_file(&self) -> String {
        fs::read_to_string(self.copy.path().join("proposals/R4/proposal.toml")).unwrap()
    }
}

#[tokio::test]
async fn squash_propose_then_reject() {
    let server = TestServer::start().await;
    let squash = SquashCommands::new("cli_squash_reject", &server).await;

    let proposed = squash.propose().succeeded();
    assert!(
        proposed.starts_with(&format!(
            "migrations directory: {}\nmerged r4_0001_squashed from dev_0001_add_phone, dev_0002_phone_index\nwrote ",
            squash.copy.argument()
        )),
        "{proposed}"
    );
    assert!(proposed.contains("0 failed"), "{proposed}");
    assert!(
        proposed.ends_with("review the proposal, then run `squash accept R4` or `squash reject R4`\n"),
        "{proposed}"
    );
    let proposal = squash.proposal_file();
    assert!(proposal.contains("[verification]\npassed = true"), "{proposal}");
    assert!(squash.copy.path().join("proposals/R4/r4_0001_squashed/up.pre.sql").exists());

    let again = squash.propose().failed_with(COMMAND_FAILED);
    assert!(again.ends_with("already exists; accept or reject that proposal first\n"), "{again}");

    assert_eq!(
        squash.run(&["reject", "R4"], false).succeeded(),
        format!("migrations directory: {}\nrejected the squash proposal for R4\n", squash.copy.argument())
    );
    assert!(!squash.copy.path().join("proposals").exists());
    let missing = squash.run(&["reject", "R4"], false).failed_with(COMMAND_FAILED);
    assert!(missing.starts_with("error: no squash proposal for R4"), "{missing}");
}

#[tokio::test]
async fn squash_accept_cuts_the_release() {
    let server = TestServer::start().await;
    let squash = SquashCommands::new("cli_squash_accept", &server).await;
    squash.propose().succeeded();

    let accepted = squash.run(&["accept", "R4"], true).succeeded();
    assert!(accepted.contains("\nrelease R4 cut\n"), "{accepted}");
    assert!(
        accepted.contains("\nadded:   r4_0001_squashed\nremoved: dev_0001_add_phone, dev_0002_phone_index\n"),
        "{accepted}"
    );
    assert!(accepted.ends_with("run `stamp --as R4` on databases that ran the development migrations\n"), "{accepted}");

    let releases = squash.copy.releases_text();
    assert!(
        releases.contains("[[release]]\nname = \"R4\"\nparent = \"R3\"\nmigrations = [\"r4_0001_squashed\"]"),
        "{releases}"
    );
    assert!(releases.contains("[development]\nparent = \"R4\"\nmigrations = []"), "{releases}");
    assert!(squash.copy.path().join("r4_0001_squashed/down.pre.sql").exists());
    assert!(!squash.copy.path().join("proposals").exists());
}

#[tokio::test]
async fn squash_accept_refuses_a_proposal_that_is_not_equivalent() {
    let server = TestServer::start().await;
    let squash = SquashCommands::new("cli_squash_not_equivalent", &server).await;
    squash.propose().succeeded();
    let up = squash.copy.path().join("proposals/R4/r4_0001_squashed/up.pre.sql");
    fs::write(&up, fs::read_to_string(&up).unwrap().replace("(phone)", "(phone, rid)")).unwrap();
    let releases_before = squash.copy.releases_text();

    let stderr = squash.run(&["accept", "R4"], true).failed_with(COMMAND_FAILED);
    assert_eq!(
        stderr,
        "error: the proposal for R4 is not equivalent to the development migrations; nothing was changed\n"
    );
    assert_eq!(squash.copy.releases_text(), releases_before);
    assert!(squash.copy.path().join("dev_0002_phone_index").exists());
    assert!(squash.proposal_file().contains("[verification]\npassed = false"));
}

#[test]
fn squash_arguments_and_default_directory() {
    let no_action = CommandRun::new(None, &["squash"]).failed_with(INVALID_ARGUMENTS);
    assert!(
        no_action.contains("propose") && no_action.contains("accept") && no_action.contains("reject"),
        "{no_action}"
    );
    let no_name = CommandRun::new(None, &["squash", "accept"]).failed_with(INVALID_ARGUMENTS);
    assert!(no_name.contains("<RELEASE_NAME>"), "{no_name}");

    // Without --migrations-directory the embedded source directory is used
    // (read only here: there is no proposal to delete).
    let stderr = CommandRun::new(None, &["squash", "reject", "R9"]).failed_with(COMMAND_FAILED);
    let expected_path = std::path::Path::new(sqlx_schema_example::EMBEDDED_MIGRATIONS.source_directory)
        .join("proposals")
        .join("R9")
        .join("proposal.toml")
        .display()
        .to_string();
    assert!(stderr.starts_with("error: no squash proposal for R9") && stderr.contains(&expected_path), "{stderr}");
    let escaping = CommandRun::new(None, &["squash", "reject", "../R9"]).failed_with(COMMAND_FAILED);
    assert!(escaping.contains("may only contain letters, digits"), "{escaping}");
    let device = CommandRun::new(None, &["squash", "reject", "nul"]).failed_with(COMMAND_FAILED);
    assert!(device.contains("is a reserved device name on Windows"), "{device}");

    // Server arguments are checked before the proposal is written, so a
    // retry with them is not refused as "already exists".
    let copy = MigrationsCopy::new("cli_squash_without_server");
    let arguments = ["squash", "propose", "--release-name", "R4", "--migration-prefix", "r4", "--migrations-directory"];
    let no_server = CommandRun::new(None, &[&arguments[..], &[copy.argument()]].concat()).failed_with(COMMAND_FAILED);
    assert!(no_server.ends_with("error: choose --scratch-server <url> or --embedded\n"), "{no_server}");
    assert!(!copy.path().join("proposals").exists());
}

#[test]
fn dependencies_lists_reasons_and_what_to_review() {
    let output = CommandRun::new(None, &["dependencies"]).succeeded();
    assert!(output.starts_with("r1_0001_create_person\n  needs nothing\n"), "{output}");
    assert!(
        output.contains(
            "dev_0002_phone_index\n  needs r1_0001_create_person: uses table person\n  \
             needs dev_0001_add_phone: uses column person.phone\n"
        ),
        "{output}"
    );
    assert!(
        output.contains("r2_0002_normalize_names\n  needs r2_0001_split_name: declared: the Rust code"),
        "{output}"
    );
    assert!(
        output.contains("review by hand (not analysed; declare hidden dependencies in migration.toml):\n"),
        "{output}"
    );
    assert!(output.contains("  r2_0003_document_whitespace/Rust code: not analysed"), "{output}");

    let one = CommandRun::new(None, &["dependencies", "--migration", "dev_0001_add_phone"]).succeeded();
    assert_eq!(
        one,
        "dev_0001_add_phone\n  needs r1_0001_create_person: uses table person\n\nevery statement was analysed\n"
    );
    let unknown = CommandRun::new(None, &["dependencies", "--migration", "nope"]).failed_with(COMMAND_FAILED);
    assert_eq!(unknown, "error: unknown migration `nope`\n");
}

#[test]
fn release_propose_accept_and_reject_without_a_database() {
    let copy = MigrationsCopy::new("cli_release");
    let directory = copy.argument().to_owned();
    let run = |arguments: &[&str]| {
        let mut all = arguments.to_vec();
        all.extend(["--migrations-directory", &directory]);
        CommandRun::new(None, &all)
    };

    let proposed = run(&[
        "release",
        "propose",
        "--release-name",
        "R3p1",
        "--parent",
        "R3",
        "--migrations",
        "dev_0002_phone_index",
    ])
    .succeeded();
    assert!(proposed.contains("R3p1 on R3 (main-line patch):"), "{proposed}");
    assert!(
        proposed.contains("  dev_0001_add_phone: needed\n      by dev_0002_phone_index: uses column person.phone"),
        "{proposed}"
    );
    assert!(proposed.contains("not verified on a database"), "{proposed}");

    let accepted = run(&["release", "accept", "R3p1"]).succeeded();
    assert!(accepted.contains("release R3p1 added with dev_0001_add_phone, dev_0002_phone_index"), "{accepted}");
    let releases = copy.releases_text();
    assert!(releases.contains("[development]\nparent = \"R3p1\"\nmigrations = []"), "{releases}");

    // The binary still embeds the old releases.toml, so it refuses to edit
    // the accepted files any further until it is rebuilt.
    let stale = run(&[
        "release",
        "propose",
        "--release-name",
        "R1p4",
        "--parent",
        "R1p3",
        "--migrations",
        "dev_0001_add_phone",
        "--copy-prefix",
        "r1p4",
    ])
    .failed_with(COMMAND_FAILED);
    assert!(stale.contains("differ from this build") && stale.contains("rebuild"), "{stale}");

    // A fresh copy for the backport.
    let copy = MigrationsCopy::new("cli_release_backport");
    let directory = copy.argument().to_owned();
    let run = |arguments: &[&str]| {
        let mut all = arguments.to_vec();
        all.extend(["--migrations-directory", &directory]);
        CommandRun::new(None, &all)
    };
    let backport = run(&[
        "release",
        "propose",
        "--release-name",
        "R1p4",
        "--parent",
        "R1p3",
        "--migrations",
        "dev_0001_add_phone",
        "--copy-prefix",
        "r1p4",
    ])
    .succeeded();
    assert!(backport.contains("r1p4_0001_add_phone (copy of dev_0001_add_phone): selected"), "{backport}");
    run(&["release", "reject", "R1p4"]).succeeded();
    assert!(!copy.path().join("proposals").exists());

    let missing = run(&[
        "release",
        "propose",
        "--release-name",
        "R1p4",
        "--parent",
        "R1p3",
        "--migrations",
        "dev_0001_add_phone",
    ])
    .failed_with(COMMAND_FAILED);
    assert!(missing.contains("give an id prefix"), "{missing}");
    let no_migrations = CommandRun::new(None, &["release", "propose", "--release-name", "X", "--parent", "R3"])
        .failed_with(INVALID_ARGUMENTS);
    assert!(no_migrations.contains("--migrations"), "{no_migrations}");
}
