//! Compile-fail tests of `embed_migrations!`: every layout problem and every
//! malformed argument must stop the build with a clear message.
//!
//! Each `tests/ui/*.rs` file is compiled by trybuild, and its compiler output
//! must match the `.stderr` file next to it (run with `TRYBUILD=overwrite`
//! to update those after an intended message change).
//!
//! trybuild compiles the files in its own project directory, which is
//! therefore the `CARGO_MANIFEST_DIR` the macro resolves paths against. The
//! migration sets the tests use are written there first, as [`Fixture`]s
//! (each in its own folder, named by the macro's argument), so they need no
//! path back into this crate (which would depend on where the target
//! directory is) and can hold layouts git cannot (such as a stray file).

use std::fs;
use std::path::{Path, PathBuf};

/// A migration set written under `fixtures/<name>` in trybuild's project
/// directory.
struct Fixture {
    name: &'static str,
    /// Files to create in the migrations folder, as paths relative to it.
    files: &'static [&'static str],
    /// Contents of `sqlx-schema.toml`, or `None` to leave it out.
    settings: Option<&'static str>,
}

/// Valid settings for fixtures whose problem lies elsewhere.
const ONE_RELEASE: Option<&str> = Some("[releases.R1]\n[development]\nparent = \"R1\"\n");

const FIXTURES: &[Fixture] = &[
    Fixture {
        name: "misnamed_file",
        files: &["rel/R1/0001_create_person/up.pre.sql", "rel/R1/0001_create_person/up.sql"],
        settings: ONE_RELEASE,
    },
    Fixture {
        name: "not_a_directory",
        files: &["rel/R1/0001_create_person/up.pre.sql", "notes.txt"],
        settings: ONE_RELEASE,
    },
    Fixture { name: "bad_migration_id", files: &["dev/R1-Create-Person/up.pre.sql"], settings: ONE_RELEASE },
    Fixture {
        name: "duplicate_order",
        files: &["dev/0001_create_person/up.pre.sql", "dev/0001_create_person/up.pre.1.sql"],
        settings: ONE_RELEASE,
    },
    Fixture {
        name: "migration_file_not_used",
        files: &["dev/0001_create_person/up.pre.sql", "dev/0001_create_person/migration.toml"],
        settings: ONE_RELEASE,
    },
    Fixture {
        name: "malformed_settings_file",
        files: &["dev/0001_create_person/up.pre.sql"],
        settings: Some("naming = \"letters\"\n[releases.R1]\nparent = 1\n[releases.r1]\n"),
    },
    Fixture {
        name: "unknown_release_folder",
        files: &["rel/R1/0001_create_person/up.pre.sql", "rel/R9/0002_extra/up.pre.sql", "dev/12_short/up.pre.sql"],
        settings: ONE_RELEASE,
    },
];

impl Fixture {
    fn write(&self, fixtures_directory: &Path) {
        let set_directory = fixtures_directory.join(self.name);
        let migrations_directory = set_directory.join("migrations");
        for file in self.files {
            let path = migrations_directory.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "SELECT 1;\n").unwrap();
        }
        if let Some(settings) = self.settings {
            fs::create_dir_all(&set_directory).unwrap();
            fs::write(set_directory.join("sqlx-schema.toml"), settings).unwrap();
        }
    }
}

/// trybuild's project directory for this crate: `<target>/tests/trybuild/<crate>`.
fn trybuild_project_directory() -> PathBuf {
    let target_directory =
        Path::new(env!("CARGO_TARGET_TMPDIR")).parent().expect("CARGO_TARGET_TMPDIR is <target>/tmp");
    target_directory.join("tests").join("trybuild").join(env!("CARGO_PKG_NAME"))
}

#[test]
fn invalid_input_fails_to_compile() {
    let project_directory = trybuild_project_directory();
    let fixtures_directory = project_directory.join("fixtures");
    let _ = fs::remove_dir_all(&fixtures_directory);
    // A settings file at the project root would hide the missing-file case.
    let _ = fs::remove_file(project_directory.join("sqlx-schema.toml"));
    for fixture in FIXTURES {
        fixture.write(&fixtures_directory);
    }
    trybuild::TestCases::new().compile_fail("tests/ui/*.rs");
}
