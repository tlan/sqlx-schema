//! The `sqlx-schema` command's own commands, run in a temporary project:
//! init, new, releases and layout (no build, no database).

use std::fs;
use std::path::PathBuf;
use std::process::Command;

const SQLX_SCHEMA: &str = env!("CARGO_BIN_EXE_sqlx-schema");

/// A temporary workspace with one crate, removed when dropped.
struct Project(PathBuf);

impl Project {
    fn new(name: &str) -> Project {
        // Outside this repository, whose own project file lists the example.
        let root = std::env::temp_dir().join(format!("sqlx_schema_cli_{}_{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("crates/app-schema/src")).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
        fs::write(root.join("crates/app-schema/Cargo.toml"), "[package]\nname = \"app-schema\"\nedition = \"2024\"\n")
            .unwrap();
        Project(root)
    }

    /// Run `sqlx-schema` in `directory` (relative to the root); (succeeded, stdout + stderr).
    fn run(&self, directory: &str, arguments: &[&str]) -> (bool, String) {
        let output = Command::new(SQLX_SCHEMA).args(arguments).current_dir(self.0.join(directory)).output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr);
        (output.status.success(), text)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn init_lists_the_set_at_the_workspace_root_and_new_adds_migrations_anywhere_in_the_project() {
    let project = Project::new("init");
    let (ok, output) = project.run("crates/app-schema", &["init", "--naming", "timestamp", "--name", "app"]);
    assert!(ok, "{output}");
    assert!(
        output.contains("wrote sqlx-schema.toml\n") && output.contains("wrote src/bin/migrations.rs\n"),
        "{output}"
    );
    let project_file = fs::read_to_string(project.0.join(".sqlx-schema.toml")).unwrap();
    assert_eq!(project_file, "default = \"app\"\n\n[sets.app]\ncrate = \"crates/app-schema\"\n");

    // From the root, the project file finds the set.
    let (ok, output) = project.run(".", &["new", "add_phone", "--code"]);
    assert!(ok, "{output}");
    let id = output.strip_prefix("created migration ").and_then(|rest| rest.lines().next()).unwrap().to_owned();
    assert!(id.len() == "20261129143005_add_phone".len() && id.ends_with("_add_phone"), "{output}");
    let crate_directory = project.0.join("crates/app-schema");
    assert!(crate_directory.join(format!("migrations/dev/{id}/up.pre.sql")).is_file());
    assert!(
        fs::read_to_string(crate_directory.join("src/migrations/mod.rs")).unwrap().contains(&format!("pub mod m{id};"))
    );

    let (ok, output) = project.run(".", &["releases"]);
    assert!(ok, "{output}");
    assert_eq!(output, format!("development (unreleased)  parent -  migrations: {id}\n"));
    let (ok, output) = project.run("crates/app-schema/src", &["layout"]);
    assert!(ok && output.contains("follows the layout"), "{output}");

    let (ok, output) = project.run(".", &["--set", "other", "releases"]);
    assert!(!ok && output.contains("has no migration set `other`"), "{output}");
    let (ok, output) = project.run("crates/app-schema", &["init"]);
    assert!(!ok && output.contains("exists already"), "{output}");
}

#[test]
fn outside_a_migration_set_the_commands_say_how_to_start() {
    let project = Project::new("outside");
    let (ok, output) = project.run("crates/app-schema", &["new", "add_phone"]);
    assert!(!ok && output.contains("run `sqlx-schema init`"), "{output}");
}

#[test]
fn the_crate_you_stand_in_comes_before_the_project_files_default() {
    let project = Project::new("enclosing");
    fs::create_dir_all(project.0.join("crates/audit-schema/src")).unwrap();
    fs::write(
        project.0.join("crates/audit-schema/Cargo.toml"),
        "[package]\nname = \"audit-schema\"\nedition = \"2024\"\n",
    )
    .unwrap();
    assert!(project.run("crates/app-schema", &["init", "--name", "app", "--first", "app_table"]).0);
    assert!(project.run("crates/audit-schema", &["init", "--name", "audit", "--first", "audit_table"]).0);

    // The project file's default is `app`, but here the audit crate is meant.
    let (ok, output) = project.run("crates/audit-schema/src", &["releases"]);
    assert!(ok && output.contains("0001_audit_table") && !output.contains("app_table"), "{output}");
    // From the root, the default.
    let (ok, output) = project.run(".", &["releases"]);
    assert!(ok && output.contains("0001_app_table"), "{output}");
    let (ok, output) = project.run("crates/audit-schema", &["--set", "app", "releases"]);
    assert!(ok && output.contains("0001_app_table"), "--set names the set: {output}");
}
