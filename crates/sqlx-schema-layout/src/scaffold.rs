//! Creating files of a migration set: a new migration, a new set in a crate
//! (`init`), and the project file that lists a project's sets. Used by the
//! `sqlx-schema` command line; everything here works from the files alone,
//! so it works when the crate does not build.
//!
//! ```text
//! my-project/
//!   .sqlx-schema.toml          the project file: the migration sets and the default
//!   crates/app-schema/         one migration set per crate (and per database)
//! ```
//!
//! ```toml
//! # .sqlx-schema.toml
//! default = "app"
//!
//! [sets.app]
//! crate = "crates/app-schema"
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use toml_edit::{DocumentMut, Item, Table, value};

use crate::code::{CodeDirectory, declared_module};
use crate::naming::NamingScheme;
use crate::problems::Problems;
use crate::settings::{MIGRATIONS_DIRECTORY, SETTINGS_FILE, Settings};
use crate::tree::MigrationsLayout;

/// Name of the project file, at the root of a project.
pub const PROJECT_FILE: &str = ".sqlx-schema.toml";

/// A migration set listed in the project file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectSet {
    /// The set's name, e.g. `app`.
    pub name: String,
    /// Its crate directory, relative to the project root.
    pub crate_directory: PathBuf,
}

/// The project file: the migration sets of a project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectFile {
    /// The directory holding the file.
    pub root: PathBuf,
    /// The set commands use when none is named.
    pub default: Option<String>,
    /// Every set, in file order.
    pub sets: Vec<ProjectSet>,
}

/// The directories `start` and above that tools may take files from: up to
/// the repository root (a directory with `.git`) when there is one, else up
/// to the file system root.
pub fn search_directories(start: &Path) -> impl Iterator<Item = &Path> {
    let mut done = false;
    start.ancestors().take_while(move |directory| {
        if done {
            return false;
        }
        done = directory.join(".git").exists();
        true
    })
}

/// Why a file found by searching upwards must not be used, if it must not:
/// on Unix, when its directory is writable by everyone (such as `/tmp`, where
/// anyone could have put it) or the file itself is writable by everyone. A
/// planted project file would make the command run another user's code.
pub fn untrusted_location(file: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).map(|metadata| metadata.permissions().mode()).ok();
        let directory = file.parent().unwrap_or(Path::new("."));
        if mode(directory).is_some_and(|mode| mode & 0o002 != 0) {
            return Some(format!("{} is in a directory anyone can write to, so it is not used", file.display()));
        }
        if mode(file).is_some_and(|mode| mode & 0o002 != 0) {
            return Some(format!("{} is writable by everyone, so it is not used", file.display()));
        }
    }
    #[cfg(not(unix))]
    let _ = file;
    None
}

impl ProjectFile {
    /// The project file in `directory` or a directory above it, up to the
    /// repository root (see [`search_directories`]). A project file in an
    /// untrusted location ([`untrusted_location`]) is refused.
    pub fn find(directory: &Path) -> Result<Option<ProjectFile>, Problems> {
        for candidate in search_directories(directory) {
            let path = candidate.join(PROJECT_FILE);
            if path.is_file() {
                if let Some(problem) = untrusted_location(&path) {
                    return Err(Problems::one(problem));
                }
                let text =
                    fs::read_to_string(&path).map_err(|error| Problems::one(format!("{}: {error}", path.display())))?;
                return Self::parse(candidate, &text).map(Some);
            }
        }
        Ok(None)
    }

    /// Parse the text of the project file in `root`.
    pub fn parse(root: &Path, text: &str) -> Result<ProjectFile, Problems> {
        let place = PROJECT_FILE;
        let document: DocumentMut =
            text.parse().map_err(|error| Problems::one(format!("{place} is not valid TOML: {error}")))?;
        let mut problems = Problems::new();
        for (key, _) in document.iter() {
            if key != "default" && key != "sets" {
                problems.push(format!("{place}: unknown key `{key}`"));
            }
        }
        let default = document.get("default").and_then(|item| match item.as_str() {
            Some(name) => Some(name.to_owned()),
            None => {
                problems.push(format!("{place}: `default` must be a set name"));
                None
            }
        });
        let mut sets = Vec::new();
        if let Some(item) = document.get("sets") {
            match item.as_table() {
                None => problems.push(format!("{place}: `sets` must be a [sets] table")),
                Some(table) => {
                    for (name, set) in table.iter() {
                        match set.get("crate").and_then(Item::as_str) {
                            Some(path) if crate::tree::is_inside_crate(Path::new(path)) => {
                                sets.push(ProjectSet { name: name.to_owned(), crate_directory: PathBuf::from(path) })
                            }
                            Some(path) => problems.push(format!(
                                "{place}: [sets.{name}] `crate = \"{}\"` must be a relative path inside the project",
                                path.escape_debug()
                            )),
                            None => problems
                                .push(format!("{place}: [sets.{name}] needs `crate`, the set's crate directory")),
                        }
                    }
                }
            }
        }
        if let Some(default) = &default
            && !sets.iter().any(|set| &set.name == default)
        {
            problems.push(format!("{place}: the default set `{default}` is not listed"));
        }
        problems.into_result(ProjectFile { root: root.to_owned(), default, sets }, |problems| problems)
    }

    /// The crate directory of set `name`, or of the default set (or the only
    /// one) when `name` is `None`.
    pub fn set_directory(&self, name: Option<&str>) -> Result<PathBuf, String> {
        let name = match (name, &self.default, self.sets.as_slice()) {
            (Some(name), _, _) => name.to_owned(),
            (None, Some(default), _) => default.clone(),
            (None, None, [only]) => only.name.clone(),
            (None, None, _) => {
                let names: Vec<&str> = self.sets.iter().map(|set| set.name.as_str()).collect();
                return Err(format!("choose a migration set with --set ({})", names.join(", ")));
            }
        };
        self.sets
            .iter()
            .find(|set| set.name == name)
            // `crate = "."`: the set's crate is the project root itself.
            .map(|set| {
                set.crate_directory
                    .components()
                    .filter(|part| !matches!(part, std::path::Component::CurDir))
                    .fold(self.root.clone(), |path, part| path.join(part))
            })
            .ok_or_else(|| format!("{PROJECT_FILE} has no migration set `{name}`"))
    }

    /// `text` (a project file, possibly empty) with set `name` added; it
    /// becomes the default when there is none.
    pub fn with_set(text: &str, name: &str, crate_directory: &Path) -> Result<String, Problems> {
        let mut document: DocumentMut =
            text.parse().map_err(|error| Problems::one(format!("{PROJECT_FILE} is not valid TOML: {error}")))?;
        if document.get("sets").and_then(|sets| sets.get(name)).is_some() {
            return Err(Problems::one(format!("{PROJECT_FILE} already lists a migration set `{name}`")));
        }
        if document.get("default").is_none() {
            document["default"] = value(name);
        }
        if document.get("sets").is_none() {
            let mut sets = Table::new();
            sets.set_implicit(true);
            document["sets"] = Item::Table(sets);
        }
        let mut set = Table::new();
        set["crate"] = value(portable(crate_directory));
        document["sets"][name] = Item::Table(set);
        Ok(document.to_string())
    }
}

/// `path` with `/` separators.
fn portable(path: &Path) -> String {
    let parts: Vec<String> = path.components().map(|part| part.as_os_str().to_string_lossy().into_owned()).collect();
    if parts.is_empty() { ".".to_owned() } else { parts.join("/") }
}

/// What a new migration's description may contain: it becomes part of the id.
fn check_description(description: &str) -> Result<(), String> {
    let valid = !description.is_empty()
        && description
            .chars()
            .all(|character| character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_');
    if valid {
        Ok(())
    } else {
        Err(format!("the description `{description}` may only contain lowercase letters, digits and `_`"))
    }
}

/// The files `new` created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedMigration {
    /// The new migration's id.
    pub id: String,
    /// The files and folders created or changed, relative to the crate.
    pub paths: Vec<String>,
}

/// A development migration to create.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewMigration {
    /// What it does, in lowercase letters, digits and `_` (the id's second part).
    pub description: String,
    /// Also create its code file `src/migrations/m<id>.rs` and declare it.
    pub code: bool,
}

/// Create development migration `<prefix>_<description>` in the set of
/// `layout`, its prefix following the naming scheme after every existing id
/// (the next number, or `now`), and its code file when asked.
pub fn new_migration(
    layout: &MigrationsLayout,
    settings: &Settings,
    migration: &NewMigration,
    now: SystemTime,
) -> Result<CreatedMigration, Problems> {
    let NewMigration { description, code } = migration;
    let (description, code) = (description.as_str(), *code);
    check_description(description).map_err(Problems::one)?;
    let tree = layout.scan(settings).map_err(|error| error.problems)?;
    let existing: Vec<&str> = tree.migrations().map(|(_, migration)| migration.migration_id.as_str()).collect();
    let id = settings.naming.new_ids(existing, &[description], now).remove(0);
    let directory = layout.development_path().join(&id);
    let mut paths = Vec::new();
    let mut write = |path: &Path, text: &str| -> Result<(), Problems> {
        let failed = |error: std::io::Error| Problems::one(format!("{}: {error}", path.display()));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(failed)?;
        }
        fs::write(path, text).map_err(failed)?;
        paths.push(layout.relative(path));
        Ok(())
    };
    write(
        &directory.join("up.pre.sql"),
        &format!("-- {id}: the change. More pre files (up.pre.2.sql, ...) commit one after another.\n"),
    )?;
    write(&directory.join("down.pre.sql"), &format!("-- Undo {id}; delete this file if it cannot be undone.\n"))?;
    if code {
        let code = CodeDirectory::in_crate(&layout.crate_directory);
        let module_file = code.module_file();
        let mut text = if module_file.exists() {
            fs::read_to_string(&module_file)
                .map_err(|error| Problems::one(format!("{}: {error}", module_file.display())))?
        } else {
            MODULE_HEADER.to_owned()
        };
        write(&code.directory.join(format!("m{id}.rs")), &code_file(&id))?;
        if !text.ends_with('\n') && !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!("pub mod m{id};\n"));
        write(&module_file, &text)?;
    }
    Ok(CreatedMigration { id, paths })
}

const MODULE_HEADER: &str = "//! Rust code of the migrations that need more than SQL: `m<id>.rs` belongs to\n\
//! migration `<id>`, and its `EXECUTION` says how that migration runs.\n\n";

fn code_file(id: &str) -> String {
    format!(
        r#"//! `{id}`: Rust code run between its pre and post SQL files. This file is
//! part of the migration's checksum: once released, it must not change.

use sqlx_schema::sqlx::PgConnection;
use sqlx_schema::{{Execution, MigrationCode, MigrationCodeResult, MigrationContext, async_trait}};

/// How `{id}` runs: in one transaction, with [`Code`] (see `Execution` and
/// `ExecutionMode::Phased` for batched runs that can resume or abort).
pub const EXECUTION: Execution = Execution {{ code: Some(|| Box::new(Code)), ..Execution::DEFAULT }};

/// The migration's code.
#[derive(Debug)]
pub struct Code;

#[async_trait]
impl MigrationCode for Code {{
    async fn up(&self, connection: &mut PgConnection, _context: &MigrationContext) -> MigrationCodeResult {{
        let _ = connection;
        Ok(())
    }}
}}
"#
    )
}

/// What `init` creates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitOptions {
    /// How migration ids start.
    pub naming: NamingScheme,
    /// The description of a first development migration to create, if any.
    pub first_migration: Option<String>,
    /// The version requirement for the `sqlx-schema` dependency added to `Cargo.toml`.
    pub sqlx_schema_version: String,
}

/// The note `init` gives when it adds the `sqlx-schema` dependency, which
/// has no TLS unless its `tls` feature is turned on.
const TLS_NOTE: &str = "sqlx-schema was added without its `tls` feature; turn it on \
     (`sqlx-schema = { version = \"...\", features = [\"tls\"] }`) to reach a database over a network, \
     because without it `sslmode=prefer` connects in plain text and `sslmode=require` fails";

/// What `init` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitReport {
    /// Files created or changed, relative to the crate.
    pub paths: Vec<String>,
    /// Things to do by hand.
    pub notes: Vec<String>,
}

/// Make the crate in `crate_directory` a migration set: the settings file,
/// the migration folders, `src/migrations/`, the catalog in `src/lib.rs`, a
/// development binary `src/bin/migrations.rs`, a `build.rs` and the
/// dependencies. Refuses a crate that has a settings file already; files
/// that exist (a `build.rs`) are left alone and reported.
pub fn init(crate_directory: &Path, options: &InitOptions) -> Result<InitReport, Problems> {
    let manifest_path = crate_directory.join("Cargo.toml");
    let manifest = fs::read_to_string(&manifest_path)
        .map_err(|error| Problems::one(format!("{}: {error}; run init in a crate", manifest_path.display())))?;
    let mut document: DocumentMut =
        manifest.parse().map_err(|error| Problems::one(format!("Cargo.toml is not valid TOML: {error}")))?;
    let Some(package_name) = document.get("package").and_then(|package| package.get("name")).and_then(Item::as_str)
    else {
        return Err(Problems::one("Cargo.toml has no [package] name; run init in a crate, not a workspace root"));
    };
    let library_name = package_name.replace('-', "_");
    let settings_path = crate_directory.join(SETTINGS_FILE);
    if settings_path.exists() {
        return Err(Problems::one(format!("{SETTINGS_FILE} exists already; this crate is a migration set")));
    }
    let mut report = InitReport { paths: Vec::new(), notes: Vec::new() };
    // `relative` uses `/`; the path is joined part by part, so it is native.
    let mut write = |relative: &str, text: &str| -> Result<(), Problems> {
        let path = relative.split('/').fold(crate_directory.to_path_buf(), |path, part| path.join(part));
        let failed = |error: std::io::Error| Problems::one(format!("{}: {error}", path.display()));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(failed)?;
        }
        fs::write(&path, text).map_err(failed)?;
        report.paths.push(relative.to_owned());
        Ok(())
    };
    write(
        SETTINGS_FILE,
        &format!(
            "# The migration set of this crate, read by sqlx_schema::catalog!() at compile time:\n\
             # the releases' migrations are in migrations/rel/<release>/, the unreleased ones in\n\
             # migrations/dev/. `release cut` adds releases here.\n\
             naming = \"{}\"\n\
             migrations_binary = \"migrations\"\n",
            options.naming.as_str()
        ),
    )?;
    // Git keeps no empty folders; dotfiles are not migrations.
    write(&format!("{MIGRATIONS_DIRECTORY}/rel/.gitkeep"), "")?;
    write(&format!("{MIGRATIONS_DIRECTORY}/dev/.gitkeep"), "")?;
    let module_file = CodeDirectory::in_crate(crate_directory).module_file();
    if module_file.exists() {
        report.notes.push(format!(
            "{} exists; it is left alone",
            portable(module_file.strip_prefix(crate_directory).unwrap_or(&module_file))
        ));
    } else {
        write("src/migrations/mod.rs", MODULE_HEADER.trim_end())?;
    }
    let catalog_lines = "// The migration catalog: EMBEDDED_MIGRATIONS, MIGRATION_DEFINITIONS, CATALOG_DEFINITION\n\
                         // and catalog(), from sqlx-schema.toml, migrations/ and src/migrations/.\n\
                         sqlx_schema::catalog!();\n";
    let module_line = "pub mod migrations;\n";
    match fs::read_to_string(crate_directory.join("src").join("lib.rs")) {
        Ok(text) => {
            // A crate with its own `migrations` module declares it already.
            let declared = text.lines().any(|line| declared_module(line) == Some("migrations"));
            let module_line = if declared { "" } else { module_line };
            let separator = if text.ends_with('\n') { "" } else { "\n" };
            write("src/lib.rs", &format!("{text}{separator}\n{catalog_lines}{module_line}"))?
        }
        Err(_) => {
            write("src/lib.rs", &format!("//! The {package_name} migration set.\n\n{catalog_lines}{module_line}"))?
        }
    }
    if crate_directory.join("src/bin/migrations.rs").exists() {
        report.notes.push("src/bin/migrations.rs exists; it is left alone".to_owned());
    } else {
        write(
            "src/bin/migrations.rs",
            &format!(
                "//! The development and operations command line of this crate's migrations; the\n\
                 //! `sqlx-schema` command runs it for the commands that need the migrations' code.\n\n\
                 use std::process::ExitCode;\nuse std::sync::Arc;\n\n\
                 use sqlx_schema::cli::MigrationCli;\nuse sqlx_schema::verify::NoVerificationHooks;\n\n\
                 #[tokio::main]\nasync fn main() -> ExitCode {{\n    \
                 let catalog = match {library_name}::catalog() {{\n        \
                 Ok(catalog) => catalog,\n        \
                 Err(error) => {{\n            eprintln!(\"error: {{error}}\");\n            return ExitCode::FAILURE;\n        }}\n    }};\n    \
                 MigrationCli::new(catalog).development_commands(Arc::new(NoVerificationHooks)).run().await\n}}\n"
            ),
        )?;
    }
    let rerun = "println!(\"cargo:rerun-if-changed=migrations\");";
    if crate_directory.join("build.rs").exists() {
        report.notes.push(format!("build.rs exists; add `{rerun}` to it so new migrations trigger a rebuild"));
    } else {
        write(
            "build.rs",
            &format!(
                "//! Rebuild when a migration is added (edits of existing files are seen anyway).\n\n\
                 fn main() {{\n    {rerun}\n}}\n"
            ),
        )?;
    }
    if let Some(first) = &options.first_migration {
        check_description(first).map_err(Problems::one)?;
        let id = options.naming.new_ids([], &[first.as_str()], SystemTime::now()).remove(0);
        write(&format!("{MIGRATIONS_DIRECTORY}/dev/{id}/up.pre.sql"), &format!("-- {id}: the first migration.\n"))?;
        write(&format!("{MIGRATIONS_DIRECTORY}/dev/{id}/down.pre.sql"), &format!("-- Undo {id}.\n"))?;
    }
    let dependencies = document["dependencies"].or_insert(Item::Table(Table::new()));
    let mut added = Vec::new();
    if dependencies.get("sqlx-schema").is_none() {
        dependencies["sqlx-schema"] = value(options.sqlx_schema_version.as_str());
        added.push("sqlx-schema");
        report.notes.push(TLS_NOTE.to_owned());
    }
    if dependencies.get("tokio").is_none() {
        let mut tokio = toml_edit::InlineTable::new();
        tokio.insert("version", "1".into());
        tokio.insert("features", ["macros", "rt-multi-thread"].into_iter().collect::<toml_edit::Array>().into());
        dependencies["tokio"] = value(tokio);
        added.push("tokio");
    }
    if !added.is_empty() {
        let manifest_text = document.to_string();
        write("Cargo.toml", &manifest_text)?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    struct Directory(PathBuf);

    impl Directory {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("sqlx_schema_scaffold_{}_{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Directory(path)
        }

        fn read(&self, relative: &str) -> String {
            fs::read_to_string(self.0.join(relative)).unwrap()
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn init_makes_a_crate_a_migration_set_and_new_adds_migrations() {
        let directory = Directory::new("init");
        fs::write(directory.0.join("Cargo.toml"), "[package]\nname = \"app-schema\"\nedition = \"2024\"\n").unwrap();
        let options = InitOptions {
            naming: NamingScheme::Sequence,
            first_migration: Some("create_person".to_owned()),
            sqlx_schema_version: "0.2".to_owned(),
        };
        let report = init(&directory.0, &options).unwrap();
        assert_eq!(report.notes, [TLS_NOTE], "the dependency was added without TLS");
        assert!(directory.read("src/lib.rs").contains("sqlx_schema::catalog!();\npub mod migrations;"));
        let binary = directory.read("src/bin/migrations.rs");
        assert!(binary.contains("let catalog = match app_schema::catalog() {"), "{binary}");
        let manifest = directory.read("Cargo.toml");
        assert!(manifest.contains("sqlx-schema = \"0.2\"") && manifest.contains("tokio = "), "{manifest}");
        assert!(init(&directory.0, &options).unwrap_err().join("").contains("exists already"));

        let (layout, settings) = MigrationsLayout::locate(&directory.0).unwrap();
        let tree = layout.scan(&settings).unwrap();
        assert_eq!(tree.development[0].migration_id, "0001_create_person");
        assert!(settings.releases.is_empty() && settings.development_parent.is_none());

        let new = |description: &str, code| NewMigration { description: description.to_owned(), code };
        let created = new_migration(&layout, &settings, &new("add_phone", true), SystemTime::now()).unwrap();
        assert_eq!(created.id, "0002_add_phone");
        assert!(created.paths.contains(&"src/migrations/m0002_add_phone.rs".to_owned()), "{:?}", created.paths);
        assert!(directory.read("src/migrations/mod.rs").ends_with("\npub mod m0002_add_phone;\n"));
        assert!(directory.read("migrations/dev/0002_add_phone/up.pre.sql").starts_with("-- 0002_add_phone"));
        let refused = new_migration(&layout, &settings, &new("Add-Phone", false), SystemTime::now()).unwrap_err();
        assert!(refused.join("").contains("may only contain"), "{refused:?}");
    }

    #[test]
    fn new_declares_code_in_a_module_file_beside_the_code_folder() {
        let directory = Directory::new("module_beside");
        fs::write(directory.0.join(SETTINGS_FILE), "naming = \"sequence\"\n").unwrap();
        fs::create_dir_all(directory.0.join("migrations").join("dev")).unwrap();
        fs::create_dir_all(directory.0.join("src")).unwrap();
        fs::write(directory.0.join("src").join("migrations.rs"), "//! Code.\n").unwrap();
        let (layout, settings) = MigrationsLayout::locate(&directory.0).unwrap();
        let new = NewMigration { description: "add_phone".to_owned(), code: true };
        new_migration(&layout, &settings, &new, SystemTime::now()).unwrap();
        assert_eq!(directory.read("src/migrations.rs"), "//! Code.\npub mod m0001_add_phone;\n");
        assert!(!directory.0.join("src").join("migrations").join("mod.rs").exists(), "two module files do not compile");
    }

    #[test]
    fn init_keeps_a_migrations_module_the_crate_declares() {
        let directory = Directory::new("own_module");
        fs::write(directory.0.join("Cargo.toml"), "[package]\nname = \"app\"\nedition = \"2024\"\n").unwrap();
        fs::create_dir_all(directory.0.join("src")).unwrap();
        fs::write(directory.0.join("src").join("lib.rs"), "pub mod migrations;\n").unwrap();
        fs::write(directory.0.join("src").join("migrations.rs"), "//! Code.\n").unwrap();
        let options = InitOptions {
            naming: NamingScheme::Sequence,
            first_migration: None,
            sqlx_schema_version: "0.2".to_owned(),
        };
        let report = init(&directory.0, &options).unwrap();
        assert_eq!(report.notes, ["src/migrations.rs exists; it is left alone", TLS_NOTE]);
        let library = directory.read("src/lib.rs");
        assert_eq!(library.matches("mod migrations").count(), 1, "{library}");
        assert!(library.contains("sqlx_schema::catalog!();"), "{library}");
    }

    #[test]
    fn new_follows_the_timestamp_scheme() {
        let directory = Directory::new("timestamp");
        fs::write(directory.0.join(SETTINGS_FILE), "naming = \"timestamp\"\n").unwrap();
        fs::create_dir_all(directory.0.join("migrations/dev")).unwrap();
        let (layout, settings) = MigrationsLayout::locate(&directory.0).unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(1_795_962_605);
        let new = |description: &str| NewMigration { description: description.to_owned(), code: false };
        let created = new_migration(&layout, &settings, &new("add_phone"), now).unwrap();
        assert_eq!(created.id, "20261129143005_add_phone");
        let again = new_migration(&layout, &settings, &new("add_fax"), now).unwrap();
        assert_eq!(again.id, "20261129143006_add_fax", "after the existing one, even within the same second");
    }

    #[test]
    fn the_project_file_lists_sets_and_a_default() {
        let root = Path::new("/project");
        let text = ProjectFile::with_set("", "app", Path::new("crates/app-schema")).unwrap();
        let text = ProjectFile::with_set(&text, "audit", Path::new("crates/audit-schema")).unwrap();
        let file = ProjectFile::parse(root, &text).unwrap();
        assert_eq!(file.default.as_deref(), Some("app"));
        assert_eq!(file.set_directory(None).unwrap(), root.join("crates/app-schema"));
        assert_eq!(file.set_directory(Some("audit")).unwrap(), root.join("crates/audit-schema"));
        assert!(file.set_directory(Some("other")).unwrap_err().contains("no migration set `other`"));
        assert!(ProjectFile::with_set(&text, "app", Path::new("x")).unwrap_err().join("").contains("already lists"));
        let problems = ProjectFile::parse(root, "default = \"x\"\ncolour = 1\n").unwrap_err().join("\n");
        assert!(problems.contains("unknown key `colour`") && problems.contains("`x` is not listed"), "{problems}");
        for path in ["/tmp/evil", "../evil", "crates/../../evil"] {
            let problems = ProjectFile::parse(root, &format!("[sets.x]\ncrate = \"{path}\"\n")).unwrap_err().join("");
            assert!(problems.contains("must be a relative path inside the project"), "{path}: {problems}");
        }
    }

    #[test]
    fn the_search_stops_at_the_repository_root() {
        let directory = Directory::new("search");
        fs::create_dir_all(directory.0.join("repository/.git")).unwrap();
        fs::create_dir_all(directory.0.join("repository/crates/app")).unwrap();
        let start = directory.0.join("repository/crates/app");
        let searched: Vec<&Path> = search_directories(&start).collect();
        assert_eq!(searched.last().copied(), Some(directory.0.join("repository").as_path()));
        // A project file above the repository is never read.
        fs::write(directory.0.join(PROJECT_FILE), "[sets.x]\ncrate = \"repository\"\n").unwrap();
        assert_eq!(ProjectFile::find(&start).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_project_file_anyone_could_have_written_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let directory = Directory::new("untrusted");
        fs::write(directory.0.join(PROJECT_FILE), "").unwrap();
        fs::set_permissions(directory.0.join(PROJECT_FILE), fs::Permissions::from_mode(0o666)).unwrap();
        let problem = ProjectFile::find(&directory.0).unwrap_err().join("");
        assert!(problem.contains("is writable by everyone"), "{problem}");
        fs::set_permissions(directory.0.join(PROJECT_FILE), fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o777)).unwrap();
        let problem = ProjectFile::find(&directory.0).unwrap_err().join("");
        fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(problem.contains("in a directory anyone can write to"), "{problem}");
    }
}
