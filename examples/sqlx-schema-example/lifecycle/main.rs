//! The life of a migration set, the way a team lives it: a new crate set up
//! with the `sqlx-schema` command, migrations added, squashed (twice, with a
//! feature branch built before the first squash), released and retired,
//! with the crate really compiled at every step and every build kept, so
//! databases upgraded by older builds meet newer ones.
//!
//! Not part of `cargo test --workspace` (it compiles the scratch crate many
//! times); run it on purpose:
//!
//! ```text
//! cargo test -p sqlx-schema-example --test lifecycle
//! ```
//!
//! It uses the same servers as the other database tests
//! (`SQLX_SCHEMA_TEST_DATABASE_URL`, `SQLX_SCHEMA_TEST_POSTGRES_VERSION`).
//! The scratch crate lives in the system's temporary folder (outside this
//! repository, whose project file must not change). Each run keeps its own
//! target folder in `<target>/tmp/` (the scratch crates have the same name
//! and layout, so cargo would take one's build for the other's), so later
//! runs compile only the crate.

#[path = "../tests/support/mod.rs"]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use sqlx_schema::sqlx::ConnectOptions;
use support::{TestDatabase, TestServer};

/// The `sqlx-schema` command, built once.
static SQLX_SCHEMA: OnceLock<PathBuf> = OnceLock::new();

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").canonicalize().unwrap()
}

/// The target folder of `name`'s builds.
fn target_directory(name: &str) -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("lifecycle-target-{name}"))
}

fn cargo(target: &Path) -> Command {
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command.env("CARGO_TARGET_DIR", target);
    command
}

/// Run `command`; (succeeded, stdout + stderr).
fn output_of(mut command: Command) -> (bool, String) {
    let output = command.output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr);
    (output.status.success(), text)
}

fn sqlx_schema_command() -> &'static Path {
    SQLX_SCHEMA.get_or_init(|| {
        let target = target_directory("command");
        let mut command = cargo(&target);
        command.args(["build", "--quiet", "-p", "sqlx-schema-cli", "--bin", "sqlx-schema", "--manifest-path"]);
        command.arg(repository().join("Cargo.toml"));
        let (ok, output) = output_of(command);
        assert!(ok, "building sqlx-schema: {output}");
        target.join("debug").join(format!("sqlx-schema{}", std::env::consts::EXE_SUFFIX))
    })
}

/// The value after `label` (e.g. `release:`) in `status` output.
fn status_line<'a>(status: &'a str, label: &str) -> &'a str {
    status
        .lines()
        .find_map(|line| line.trim_start().strip_prefix(label))
        .map_or_else(|| panic!("no `{label}` in:\n{status}"), str::trim)
}

/// A scratch workspace with one crate, `app-schema`, using this repository's
/// crates; the builds kept so far are in `bins/`.
struct Project {
    root: PathBuf,
    target: PathBuf,
    scratch_server: String,
}

impl Project {
    fn create(name: &str, server: &TestServer) -> Project {
        let root = std::env::temp_dir().join(format!("sqlx_schema_lifecycle_{}_{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("app").join("src")).unwrap();
        fs::create_dir_all(root.join("bins")).unwrap();
        let crates = repository().join("crates");
        let patch = |name: &str| format!("{name} = {{ path = '{}' }}\n", crates.join(name).display());
        fs::write(
            root.join("Cargo.toml"),
            format!(
                "[workspace]\nresolver = \"3\"\nmembers = [\"app\"]\n\n[patch.crates-io]\n{}{}{}",
                patch("sqlx-schema"),
                patch("sqlx-schema-macros"),
                patch("sqlx-schema-layout")
            ),
        )
        .unwrap();
        // The versions this repository is tested with.
        fs::copy(repository().join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
        fs::write(
            root.join("app").join("Cargo.toml"),
            "[package]\nname = \"app-schema\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n",
        )
        .unwrap();
        let scratch_server = server.administration().to_url_lossy().to_string();
        Project { root, target: target_directory(name), scratch_server }
    }

    fn app(&self) -> PathBuf {
        self.root.join("app")
    }

    fn development_folder(&self) -> PathBuf {
        self.app().join("migrations").join("dev")
    }

    /// The development migrations, in id order.
    fn development_migrations(&self) -> Vec<String> {
        let mut ids: Vec<String> = fs::read_dir(self.development_folder())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| !name.starts_with('.'))
            .collect();
        ids.sort();
        ids
    }

    fn settings_text(&self) -> String {
        fs::read_to_string(self.app().join("sqlx-schema.toml")).unwrap()
    }

    /// The keys of the settings file's `[squashed]` records.
    fn squash_records(&self) -> Vec<String> {
        let text = self.settings_text();
        text.lines()
            .skip_while(|line| line.trim() != "[squashed]")
            .skip(1)
            .take_while(|line| !line.starts_with('['))
            .filter_map(|line| line.split_once(" = ").map(|(key, _)| key.trim().to_owned()))
            .collect()
    }

    /// Run `sqlx-schema` in the crate; its output. Fails the test when it fails.
    fn sqlx_schema(&self, arguments: &[&str]) -> String {
        let (ok, output) = self.try_sqlx_schema(arguments);
        assert!(ok, "sqlx-schema {}:\n{output}", arguments.join(" "));
        output
    }

    fn try_sqlx_schema(&self, arguments: &[&str]) -> (bool, String) {
        let mut command = Command::new(sqlx_schema_command());
        command.args(arguments).current_dir(self.app()).env("CARGO_TARGET_DIR", &self.target);
        output_of(command)
    }

    /// Run `sqlx-schema` with the scratch server added (for verification).
    fn sqlx_schema_verified(&self, arguments: &[&str]) -> String {
        let mut all = arguments.to_vec();
        all.extend(["--scratch-server", &self.scratch_server]);
        self.sqlx_schema(&all)
    }

    /// Create a development migration with the command and give it `up`
    /// and `down` SQL; its id.
    fn migration(&self, description: &str, up: &str, down: &str) -> String {
        self.new_migration(&["new", description], up, down)
    }

    /// Like [`Project::migration`], with a code file whose `up` runs `code_sql`.
    fn migration_with_code(&self, description: &str, up: &str, down: &str, code_sql: &str) -> String {
        let id = self.new_migration(&["new", description, "--code"], up, down);
        let code_path = self.app().join("src").join("migrations").join(format!("m{id}.rs"));
        let template = fs::read_to_string(&code_path).unwrap();
        let placeholder = "        let _ = connection;\n";
        assert!(template.contains(placeholder), "{template}");
        let body = format!(
            "        sqlx_schema::sqlx::query({code_sql:?}).execute(&mut *connection).await?;\n        Ok(())\n"
        );
        fs::write(&code_path, template.replace(&format!("{placeholder}        Ok(())\n"), &body)).unwrap();
        id
    }

    fn new_migration(&self, arguments: &[&str], up: &str, down: &str) -> String {
        let output = self.sqlx_schema(arguments);
        let id = output.strip_prefix("created migration ").and_then(|rest| rest.lines().next()).unwrap().to_owned();
        let folder = self.development_folder().join(&id);
        fs::write(folder.join("up.pre.sql"), up).unwrap();
        fs::write(folder.join("down.pre.sql"), down).unwrap();
        id
    }

    /// Build the crate's development binary and keep a copy as `label`.
    fn build(&self, label: &str) -> Build {
        let mut command = cargo(&self.target);
        command.args(["build", "--quiet", "--bin", "migrations", "--manifest-path"]).arg(self.app().join("Cargo.toml"));
        let (ok, output) = output_of(command);
        assert!(ok, "building {label}: {output}");
        let name = format!("migrations{}", std::env::consts::EXE_SUFFIX);
        let kept = self.root.join("bins").join(format!("{label}{}", std::env::consts::EXE_SUFFIX));
        fs::copy(self.target.join("debug").join(name), &kept).unwrap();
        Build { label: label.to_owned(), binary: kept }
    }

    /// Move development migrations aside (to a feature branch), with their
    /// folders and code files (and the code files' module declarations).
    fn set_aside(&self, ids: &[&str]) {
        let code = self.app().join("src").join("migrations");
        for id in ids {
            fs::rename(self.development_folder().join(id), self.root.join(id)).unwrap();
            let code_file = code.join(format!("m{id}.rs"));
            if code_file.is_file() {
                fs::rename(&code_file, self.root.join(format!("m{id}.rs"))).unwrap();
                let module = fs::read_to_string(code.join("mod.rs")).unwrap();
                let declaration = format!("pub mod m{id};\n");
                assert!(module.contains(&declaration), "{module}");
                fs::write(code.join("mod.rs"), module.replace(&declaration, "")).unwrap();
            }
        }
    }

    /// Bring migrations set aside back (merge the feature branch).
    fn bring_back(&self, ids: &[&str]) {
        let code = self.app().join("src").join("migrations");
        for id in ids {
            fs::rename(self.root.join(id), self.development_folder().join(id)).unwrap();
            let code_file = self.root.join(format!("m{id}.rs"));
            if code_file.is_file() {
                fs::rename(&code_file, code.join(format!("m{id}.rs"))).unwrap();
                let module = fs::read_to_string(code.join("mod.rs")).unwrap();
                fs::write(code.join("mod.rs"), format!("{module}pub mod m{id};\n")).unwrap();
            }
        }
    }
}

/// The scratch crate is removed after a passing run and kept after a
/// failing one, to look at.
impl Drop for Project {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

/// One kept build of the crate's development binary.
struct Build {
    label: String,
    binary: PathBuf,
}

impl Build {
    fn try_run(&self, database: &TestDatabase, arguments: &[&str]) -> (bool, String) {
        let mut command = Command::new(&self.binary);
        command.args(arguments).arg("--database-url").arg(database.connect_options().to_url_lossy().to_string());
        output_of(command)
    }

    fn run(&self, database: &TestDatabase, arguments: &[&str]) -> String {
        let (ok, output) = self.try_run(database, arguments);
        assert!(ok, "{} {} on {}:\n{output}", self.label, arguments.join(" "), database.name);
        output
    }

    fn upgrade(&self, database: &TestDatabase) -> String {
        self.run(database, &["upgrade"])
    }

    /// The release the database is at, as `status` says.
    fn release_of(&self, database: &TestDatabase) -> String {
        status_line(&self.run(database, &["status"]), "release:").to_owned()
    }
}

/// Whether `database` recorded migration `id`.
async fn has_migration(database: &TestDatabase, id: &str) -> bool {
    database.count(&format!("SELECT count(*) FROM public.migration_state WHERE migration_id = '{id}'")).await == 1
}

async fn lifecycle(name: &str, record: &str) {
    let server = TestServer::start().await;
    let database = |suffix: &str| {
        let server = Arc::clone(&server);
        let name = format!("{name}_{suffix}");
        async move { server.create_database(&name).await }
    };
    let project = Project::create(name, &server);

    // A new crate becomes a migration set; the first release.
    project.sqlx_schema(&["init", "--naming", "sequence", "--name", "app"]);
    project.migration(
        "create_person",
        "CREATE TABLE person (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, full_name text NOT NULL);\n",
        "DROP TABLE person;\n",
    );
    project.migration(
        "add_email",
        "ALTER TABLE person ADD COLUMN email text;\n",
        "ALTER TABLE person DROP COLUMN email;\n",
    );
    project.sqlx_schema_verified(&["release", "cut", "R1"]);
    let r1 = project.build("r1");
    let production = database("production").await;
    let production_left_at_r1 = database("production_left_at_r1").await;
    for database in [&production, &production_left_at_r1] {
        r1.upgrade(database);
        let mut connection = database.connect().await;
        sqlx_schema::sqlx::raw_sql(
            "INSERT INTO person (full_name) SELECT 'person ' || n FROM generate_series(1, 50) n",
        )
        .execute(&mut connection)
        .await
        .unwrap();
        database.close(connection).await;
        assert_eq!(r1.release_of(database), "R1");
    }

    // Development: a column and code that fills it. Lab A takes this build.
    let add_phone = project.migration(
        "add_phone",
        "ALTER TABLE person ADD COLUMN phone text;\n",
        "ALTER TABLE person DROP COLUMN phone;\n",
    );
    let fill_phone = project.migration_with_code(
        "fill_phone",
        "ALTER TABLE person ADD COLUMN phone_filled boolean NOT NULL DEFAULT false;\n",
        "ALTER TABLE person DROP COLUMN phone_filled;\n",
        "UPDATE person SET phone = 'unknown', phone_filled = true WHERE phone IS NULL",
    );
    let development_1 = project.build("development_1");
    let lab_a = database("lab_a").await;
    development_1.upgrade(&lab_a);
    // Lab D takes this build and then none until long after.
    let lab_d = database("lab_d").await;
    development_1.upgrade(&lab_d);

    // A feature branch adds two migrations and its build runs in lab F;
    // main squashes without them.
    // With code: squashed after the first squash's result, its SQL lies
    // between two code steps, only in the merged code file.
    let add_note = project.migration_with_code(
        "add_note",
        "ALTER TABLE person ADD COLUMN note text;\n",
        "ALTER TABLE person DROP COLUMN note;\n",
        "UPDATE person SET note = 'none' WHERE note IS NULL",
    );
    let index_note =
        project.migration("index_note", "CREATE INDEX person_note ON person (note);\n", "DROP INDEX person_note;\n");
    let feature = project.build("feature");
    let lab_f = database("lab_f").await;
    feature.upgrade(&lab_f);
    project.set_aside(&[&add_note, &index_note]);

    project.sqlx_schema_verified(&["squash", "propose", "--record", record]);
    project.sqlx_schema_verified(&["squash", "accept"]);
    let [first_squash] = project.development_migrations().try_into().unwrap_or_else(|ids| panic!("{ids:?}"));
    assert!(first_squash.ends_with("_squashed"), "{first_squash}");
    let development_2 = project.build("development_2");
    let lab_b = database("lab_b").await;
    development_2.upgrade(&lab_b);
    // Lab A ran the originals: recognised, nothing to run.
    assert_eq!(development_2.release_of(&lab_a), "development");
    assert_eq!(development_2.upgrade(&lab_a).trim(), "nothing to do");
    assert!(has_migration(&lab_a, &first_squash).await && !has_migration(&lab_a, &add_phone).await);

    // The branch is merged: labs A and B run its migrations.
    project.bring_back(&[&add_note, &index_note]);
    let development_3 = project.build("development_3");
    for lab in [&lab_a, &lab_b] {
        development_3.upgrade(lab);
        assert_eq!(development_3.release_of(lab), "development");
    }

    // The squash's result is squashed again with the branch's migrations.
    project.sqlx_schema_verified(&["squash", "propose", "--record", record]);
    project.sqlx_schema_verified(&["squash", "accept"]);
    let [merged] = project.development_migrations().try_into().unwrap_or_else(|ids| panic!("{ids:?}"));
    assert!(merged.starts_with(&format!("{first_squash}_")), "{merged}");
    let settings = project.settings_text();
    let development_4 = project.build("development_4");
    // Labs A and B ran the first squash and the branch; lab F ran the
    // originals of both and skipped every build since.
    for lab in [&lab_a, &lab_b, &lab_f] {
        assert_eq!(development_4.release_of(lab), "development", "{}\n{settings}", lab.name);
        assert_eq!(development_4.upgrade(lab).trim(), "nothing to do");
        assert!(has_migration(lab, &merged).await, "{}", lab.name);
        assert_eq!(lab.count("SELECT count(*) FROM public.migration_state").await, 3, "{}", lab.name);
    }
    // Lab D ran the first squash's originals but not the branch, which no
    // build has as a migration of its own any more: refused, never changed;
    // a build from between the squashes brings it up first.
    let (ok, refused) = development_4.try_run(&lab_d, &["upgrade"]);
    let advice = if record == "hash+ids" {
        format!("upgrade it first with an older build (one that has {first_squash}, from between that squash")
    } else {
        "upgrade it first with an older build (one from between the squash that replaced them".to_owned()
    };
    assert!(!ok && refused.contains(&advice), "{refused}");
    assert!(refused.contains(&format!("{add_phone}, {fill_phone}")), "{refused}");
    assert!(has_migration(&lab_d, &fill_phone).await);
    development_3.upgrade(&lab_d);
    assert_eq!(development_4.upgrade(&lab_d).trim(), "nothing to do");
    assert!(has_migration(&lab_d, &merged).await);

    // Release 2: production runs the merged migration, code included.
    project.sqlx_schema_verified(&["release", "cut", "R2"]);
    let r2 = project.build("r2");
    r2.upgrade(&production);
    assert_eq!(r2.release_of(&production), "R2");
    // The cut wrote R2's expected schema, which the build embeds: production
    // matches it, checked without a scratch server.
    assert!(project.app().join("migrations/rel/R2/schema.json").is_file());
    let verified = r2.run(&production, &["schema", "verify"]);
    assert!(verified.starts_with("the schema matches R2's expected schema"), "{verified}");
    assert_eq!(production.count("SELECT count(*) FROM person WHERE phone = 'unknown' AND phone_filled").await, 50);
    for lab in [&lab_a, &lab_b, &lab_f] {
        assert_eq!(r2.upgrade(lab).trim(), "nothing to do", "{}", lab.name);
        assert_eq!(r2.release_of(lab), "R2", "{}", lab.name);
    }
    let fresh = database("fresh_r2").await;
    r2.upgrade(&fresh);
    assert_eq!(r2.release_of(&fresh), "R2");
    // A build of R1 does not know what R2 ran.
    let (ok, newer) = r1.try_run(&production, &["upgrade"]);
    assert!(!ok && newer.contains(&format!("does not know: {merged}")), "{newer}");

    // Release 3, then R1 reaches its end of life.
    project.migration(
        "add_city",
        "ALTER TABLE person ADD COLUMN city text;\n",
        "ALTER TABLE person DROP COLUMN city;\n",
    );
    project.sqlx_schema_verified(&["release", "cut", "R3"]);
    let r3 = project.build("r3");
    r3.upgrade(&production);
    // The first squash's record is kept: databases that ran its originals
    // are followed through it to the merged migration.
    assert_eq!(project.squash_records().len(), 2, "{}", project.settings_text());
    project.sqlx_schema_verified(&["release", "retire", "--into", "R2", "--record", record]);
    // The baseline replaced the merged migration: the record that led to it
    // leads nowhere now and is gone, leaving the baseline's.
    assert_eq!(project.squash_records(), ["0001_baseline"], "{}", project.settings_text());
    // The SQL between the merged code's steps is in the baseline too.
    let baseline: String = fs::read_dir(project.app().join("migrations").join("rel").join("R2").join("0001_baseline"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert!(baseline.contains("ADD COLUMN note"), "{baseline}");
    let retired = project.build("retired");
    assert_eq!(retired.release_of(&production), "R3");
    assert_eq!(retired.upgrade(&production).trim(), "nothing to do");
    for lab in [&lab_a, &fresh] {
        retired.upgrade(lab);
        assert_eq!(retired.release_of(lab), "R3", "{}", lab.name);
    }
    let fresh = database("fresh_retired").await;
    retired.upgrade(&fresh);
    assert_eq!(retired.release_of(&fresh), "R3");
    // A database still at R1 needs a build from before the retirement first.
    let (ok, too_old) = retired.try_run(&production_left_at_r1, &["upgrade"]);
    let advice = if record == "hash+ids" {
        // The baseline's record names what it replaced.
        "upgrade it first with an older build (one from before 0001_baseline replaced them)"
    } else {
        // The build knows none of its migrations, so it may also come from
        // another migration set.
        "does not know: 0001_create_person, 0002_add_email; upgrade with a newer build (or, if this build squashed or retired them, with an older one first); if another migration set made it (such as one of sqlx-schema 0.1), `stamp` it as the release whose schema it has"
    };
    assert!(!ok && too_old.contains(advice), "{too_old}");
    r2.upgrade(&production_left_at_r1);
    retired.upgrade(&production_left_at_r1);
    assert_eq!(retired.release_of(&production_left_at_r1), "R3");
    assert_eq!(production_left_at_r1.count("SELECT count(*) FROM person WHERE phone = 'unknown'").await, 50);
}

#[tokio::test]
async fn a_migration_set_from_init_to_retirement_with_named_squash_records() {
    lifecycle("named", "hash+ids").await;
}

#[tokio::test]
async fn a_migration_set_from_init_to_retirement_with_hashed_squash_records() {
    lifecycle("hashed", "hash").await;
}
