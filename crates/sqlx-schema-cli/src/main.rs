//! `sqlx-schema`: create migration sets and migrations from the files alone
//! (so it works when the crate does not build), and run every other command
//! through the set's own development binary, which has the migrations'
//! Rust code:
//!
//! ```text
//! sqlx-schema init [--naming sequence|timestamp] [--first DESCRIPTION] [--name SET]
//! sqlx-schema new DESCRIPTION [--code]
//! sqlx-schema releases | layout       from the files
//! sqlx-schema <anything else>          e.g. release cut R4 --scratch-server URL, verify, status, upgrade
//! [--set NAME] [--crate DIR]           which migration set
//! ```
//!
//! The migration set is the one `--crate` names; else with `--set` the one
//! the project file `.sqlx-schema.toml` names; else the crate the current
//! directory is in, when it is a migration set; else the project file's
//! `default`. Files are looked for up to the repository root only, and files
//! in directories anyone can write to are refused.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::SystemTime;

use clap::{Parser, Subcommand};
use sqlx_schema_layout::scaffold::{
    InitOptions, NewMigration, PROJECT_FILE, ProjectFile, init, new_migration, search_directories, untrusted_location,
};
use sqlx_schema_layout::settings::SETTINGS_FILE;
use sqlx_schema_layout::{MigrationsLayout, NamingScheme, Settings};

#[derive(Parser)]
#[command(
    name = "sqlx-schema",
    version,
    about = "Create migration sets and migrations, and run a set's migration commands"
)]
struct Arguments {
    /// The migration set to use, by its name in the project file.
    #[arg(long, global = true)]
    set: Option<String>,
    /// The crate directory of the migration set (instead of the project file or the current crate).
    #[arg(long = "crate", global = true)]
    crate_directory: Option<PathBuf>,
    #[command(subcommand)]
    command: CommandLine,
}

#[derive(Subcommand)]
enum CommandLine {
    /// Make the current crate (or --crate) a migration set: the settings file, the migration folders,
    /// src/migrations/, the catalog in src/lib.rs, the development binary src/bin/migrations.rs,
    /// build.rs and the dependencies; and list it in the project file.
    Init {
        /// How migration ids start: `sequence` (0001_name) or `timestamp` (YYYYMMDDHHmmSS_name).
        #[arg(long, default_value = "sequence")]
        naming: String,
        /// Create a first development migration with this description.
        #[arg(long)]
        first: Option<String>,
        /// The set's name in the project file (default: the name of the crate's directory).
        #[arg(long)]
        name: Option<String>,
    },
    /// Create a development migration `<prefix>_<description>`, its prefix following the naming scheme.
    New {
        /// What it does, in lowercase letters, digits and `_`, e.g. `add_phone`.
        description: String,
        /// Also create its code file `src/migrations/m<id>.rs`.
        #[arg(long)]
        code: bool,
    },
    /// Show the releases and their migrations, from the files.
    Releases,
    /// Check the settings file and the migration folders.
    Layout,
    /// Any other command runs in the set's development binary (`cargo run --bin <migrations_binary>`).
    #[command(external_subcommand)]
    Project(Vec<OsString>),
}

fn main() -> ExitCode {
    let arguments = Arguments::parse();
    match run(arguments) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(arguments: Arguments) -> Result<ExitCode, String> {
    let current = std::env::current_dir().map_err(|error| format!("the current directory: {error}"))?;
    match arguments.command {
        CommandLine::Init { naming, first, name } => {
            let naming = NamingScheme::parse(&naming).ok_or("--naming must be `sequence` or `timestamp`")?;
            let crate_directory = arguments.crate_directory.unwrap_or(current);
            let options = InitOptions {
                naming,
                first_migration: first,
                sqlx_schema_version: env!("CARGO_PKG_VERSION").to_owned(),
            };
            let report = init(&crate_directory, &options).map_err(|problems| problems.join("\n  "))?;
            for path in &report.paths {
                println!("wrote {path}");
            }
            for note in &report.notes {
                println!("note: {note}");
            }
            register(&crate_directory, name)?;
            println!(
                "next: `sqlx-schema new <description>` adds a migration; `sqlx-schema release cut <name> --scratch-server <url>` releases them"
            );
            Ok(ExitCode::SUCCESS)
        }
        CommandLine::New { description, code } => {
            let (layout, settings) = locate(&current, arguments.crate_directory, arguments.set.as_deref())?;
            let created = new_migration(&layout, &settings, &NewMigration { description, code }, SystemTime::now())
                .map_err(|problems| problems.join("\n  "))?;
            println!("created migration {}", created.id);
            for path in &created.paths {
                println!("  {path}");
            }
            Ok(ExitCode::SUCCESS)
        }
        CommandLine::Releases => {
            let (layout, settings) = locate(&current, arguments.crate_directory, arguments.set.as_deref())?;
            let tree = layout.scan(&settings).map_err(|error| error.problems.join("\n  "))?;
            for (release, folder) in settings.releases.iter().zip(&tree.releases) {
                let ids: Vec<&str> =
                    folder.migrations.iter().map(|migration| migration.migration_id.as_str()).collect();
                println!(
                    "{}  parent {}  migrations: {}",
                    release.name,
                    release.parent.as_deref().unwrap_or("-"),
                    ids.join(", ")
                );
            }
            let ids: Vec<&str> = tree.development.iter().map(|migration| migration.migration_id.as_str()).collect();
            println!(
                "development (unreleased)  parent {}  migrations: {}",
                settings.development_parent.as_deref().unwrap_or("-"),
                ids.join(", ")
            );
            Ok(ExitCode::SUCCESS)
        }
        CommandLine::Layout => {
            let (layout, settings) = locate(&current, arguments.crate_directory, arguments.set.as_deref())?;
            layout.scan(&settings).map_err(|error| error.problems.join("\n  "))?;
            println!("the migration set in {} follows the layout", layout.crate_directory.display());
            Ok(ExitCode::SUCCESS)
        }
        CommandLine::Project(command) => {
            let (layout, settings) = locate(&current, arguments.crate_directory, arguments.set.as_deref())?;
            let binary = settings.migrations_binary.clone().unwrap_or_else(|| "migrations".to_owned());
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let status = Command::new(cargo)
                .arg("run")
                .arg("--quiet")
                .arg("--manifest-path")
                .arg(layout.crate_directory.join("Cargo.toml"))
                // One argument, so the name can never be taken for a cargo option.
                .arg(format!("--bin={binary}"))
                .arg("--")
                .args(&command)
                .status()
                .map_err(|error| format!("running cargo: {error}"))?;
            Ok(status.code().map_or(ExitCode::FAILURE, |code| ExitCode::from(u8::try_from(code).unwrap_or(1))))
        }
    }
}

/// The migration set to work on: `--crate`; else, without `--set`, the crate
/// around `current` that has a settings file; else the project file's set.
/// Searches stop at the repository root, and files in untrusted locations
/// are refused (see `sqlx_schema_layout::scaffold::untrusted_location`).
fn locate(
    current: &Path,
    crate_directory: Option<PathBuf>,
    set: Option<&str>,
) -> Result<(MigrationsLayout, Settings), String> {
    let enclosing_crate = || -> Result<Option<PathBuf>, String> {
        for directory in search_directories(current) {
            let settings = directory.join(SETTINGS_FILE);
            if settings.is_file() && directory.join("Cargo.toml").is_file() {
                if let Some(problem) = untrusted_location(&settings) {
                    return Err(problem);
                }
                return Ok(Some(directory.to_owned()));
            }
        }
        Ok(None)
    };
    let crate_directory = match (crate_directory, set) {
        (Some(directory), _) => directory,
        (None, None) => match enclosing_crate()? {
            Some(directory) => directory,
            None => match ProjectFile::find(current).map_err(|problems| problems.join("\n  "))? {
                Some(project) => project.set_directory(None)?,
                None => {
                    return Err(format!(
                        "no migration set here: no crate with {SETTINGS_FILE} and no {PROJECT_FILE}; run `sqlx-schema init`"
                    ));
                }
            },
        },
        (None, Some(set)) => match ProjectFile::find(current).map_err(|problems| problems.join("\n  "))? {
            Some(project) => project.set_directory(Some(set))?,
            None => return Err(format!("--set needs a project file {PROJECT_FILE}")),
        },
    };
    MigrationsLayout::locate(&crate_directory).map_err(|error| error.problems.join("\n  "))
}

/// Whether `directory` holds a Cargo workspace root (a `Cargo.toml` with a
/// `[workspace]` table).
fn is_workspace_root(directory: &Path) -> bool {
    std::fs::read_to_string(directory.join("Cargo.toml"))
        .ok()
        .and_then(|text| text.parse::<sqlx_schema_layout::toml_edit::DocumentMut>().ok())
        .is_some_and(|document| document.get("workspace").is_some_and(|item| item.is_table()))
}

/// List the set in `crate_directory` in the project file: the one above it,
/// else a new one at the workspace root (or the crate).
fn register(crate_directory: &Path, name: Option<String>) -> Result<(), String> {
    let crate_directory = crate_directory.canonicalize().map_err(|error| error.to_string())?;
    let root = match ProjectFile::find(&crate_directory).map_err(|problems| problems.join("\n  "))? {
        Some(project) => project.root,
        None => search_directories(&crate_directory)
            .skip(1)
            .find(|directory| is_workspace_root(directory))
            .unwrap_or(&crate_directory)
            .to_owned(),
    };
    let name = match name {
        Some(name) => name,
        None => {
            crate_directory.file_name().map_or_else(|| "default".to_owned(), |name| name.to_string_lossy().into_owned())
        }
    };
    let relative = crate_directory.strip_prefix(&root).unwrap_or(&crate_directory);
    let path = root.join(PROJECT_FILE);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let text = ProjectFile::with_set(&text, &name, relative).map_err(|problems| problems.join("\n  "))?;
    std::fs::write(&path, text).map_err(|error| format!("{}: {error}", path.display()))?;
    println!("listed the migration set `{name}` in {}", path.display());
    Ok(())
}
