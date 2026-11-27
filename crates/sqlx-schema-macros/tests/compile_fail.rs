//! Compile-fail tests of `embed_migrations!`: every layout problem and every
//! malformed argument must stop the build with a clear message.
//!
//! Each `tests/ui/*.rs` file is compiled by trybuild, and its compiler output
//! must match the `.stderr` file next to it (run with `TRYBUILD=overwrite`
//! to update those after an intended message change).
//!
//! trybuild compiles the files in its own project directory, which is
//! therefore the `CARGO_MANIFEST_DIR` the macro resolves paths against. The
//! migrations directories the tests use are written there first, as
//! [`Fixture`]s, so they need no path back into this crate (which would
//! depend on where the target directory is) and can hold layouts git cannot
//! (such as a stray file).

use std::fs;
use std::path::{Path, PathBuf};

/// A migrations directory written under `fixtures/<name>` in trybuild's
/// project directory.
struct Fixture {
    name: &'static str,
    /// Files to create, as paths relative to the migrations directory.
    files: &'static [&'static str],
    /// Contents of `releases.toml`, or `None` to leave it out.
    releases: Option<&'static str>,
}

/// A valid `releases.toml` for fixtures whose problem lies elsewhere.
const ONE_RELEASE: Option<&str> = Some(
    "[[release]]\nname = \"R1\"\nmigrations = [\"r1_0001_create_person\"]\n[development]\nparent = \"R1\"\nmigrations = []\n",
);

const FIXTURES: &[Fixture] = &[
    Fixture {
        name: "misnamed_file",
        files: &["r1_0001_create_person/up.pre.sql", "r1_0001_create_person/up.sql"],
        releases: ONE_RELEASE,
    },
    Fixture {
        name: "not_a_directory",
        files: &["r1_0001_create_person/up.pre.sql", "notes.txt"],
        releases: ONE_RELEASE,
    },
    Fixture { name: "bad_migration_id", files: &["R1-Create-Person/up.pre.sql"], releases: ONE_RELEASE },
    Fixture {
        name: "duplicate_order",
        files: &["r1_0001_create_person/up.pre.sql", "r1_0001_create_person/up.pre.1.sql"],
        releases: ONE_RELEASE,
    },
    Fixture {
        name: "malformed_migration_file",
        files: &["r1_0001_create_person/up.pre.sql", "r1_0001_create_person/migration.toml"],
        releases: ONE_RELEASE,
    },
    Fixture { name: "missing_releases_file", files: &["r1_0001_create_person/up.pre.sql"], releases: None },
    Fixture {
        name: "malformed_releases_file",
        files: &["r1_0001_create_person/up.pre.sql"],
        releases: Some("[[release]]\nparent = 1\nmigrations = \"r1_0001_create_person\"\n"),
    },
    Fixture {
        name: "releases_disagree_with_directories",
        files: &["r1_0001_create_person/up.pre.sql", "r1_0002_unlisted/up.pre.sql"],
        releases: Some(
            "[[release]]\nname = \"R1\"\nmigrations = [\"r1_0001_create_person\", \"r1_0003_missing\"]\n\
             [development]\nparent = \"R1\"\nmigrations = []\n",
        ),
    },
];

impl Fixture {
    fn write(&self, fixtures_directory: &Path) {
        let migrations_directory = fixtures_directory.join(self.name);
        for file in self.files {
            let path = migrations_directory.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            // migration.toml gets a dependency without its required reason.
            let contents = if file.ends_with("migration.toml") {
                "[[depends_on]]\nmigration = \"r0_0001_base\"\n"
            } else {
                "SELECT 1;\n"
            };
            fs::write(&path, contents).unwrap();
        }
        if let Some(releases) = self.releases {
            fs::create_dir_all(&migrations_directory).unwrap();
            fs::write(migrations_directory.join("releases.toml"), releases).unwrap();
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
    let fixtures_directory = trybuild_project_directory().join("fixtures");
    let _ = fs::remove_dir_all(&fixtures_directory);
    for fixture in FIXTURES {
        fixture.write(&fixtures_directory);
    }
    trybuild::TestCases::new().compile_fail("tests/ui/*.rs");
}
