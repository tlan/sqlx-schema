//! The `embed_migrations!` macro of `sqlx-schema`.
//!
//! Use it through `sqlx_schema::embed_migrations!`; this crate exists only
//! because procedural macros must live in a crate of their own. It has no
//! dependencies, so it compiles in a moment.
//!
//! The macro scans a migrations directory at compile time and expands to a
//! `&'static [sqlx_schema::EmbeddedMigration]` with every SQL file included
//! via `include_str!`. The layout it expects:
//!
//! ```text
//! migrations/
//!   r2_0001_split_name/
//!     up.pre.sql          pre phase of the up direction
//!     up.pre.2.sql        more pre files run in order of their number
//!     up.post.sql         post phase (optional)
//!     up.abort.sql        undoes the up pre phase when a half-done migration is aborted (optional)
//!     down.pre.sql        the same for the down direction (optional)
//! ```
//!
//! An unnumbered pre or post file counts as number 1. Anything that does not
//! fit the layout is a compile error: a misnamed SQL file must never be
//! silently ignored.

use std::path::{Path, PathBuf};

use proc_macro::TokenStream;

use sqlx_schema_layout::files::DirectionFilePaths;
use sqlx_schema_layout::{MigrationDirectory, RELEASES_FILE, ReleasesFile, scan_migrations_directory};

/// Embed a migrations directory, relative to the crate's `Cargo.toml`: every
/// migration directory and the release tree from its `releases.toml`.
///
/// ```ignore
/// pub static EMBEDDED_MIGRATIONS: sqlx_schema::EmbeddedMigrations =
///     sqlx_schema::embed_migrations!("migrations");
/// ```
///
/// Fails to compile when a file name breaks the layout, `releases.toml` is
/// missing or malformed, a release lists a migration without a directory,
/// or a directory is not listed in any release.
///
/// Edits of existing SQL files trigger a rebuild on their own. Cargo cannot
/// see *new* files in the directory, so add a `build.rs` containing
/// `println!("cargo:rerun-if-changed=migrations");`.
#[proc_macro]
pub fn embed_migrations(input: TokenStream) -> TokenStream {
    match expand(input) {
        Ok(output) => output,
        Err(message) => compile_error(&message),
    }
}

fn expand(input: TokenStream) -> Result<TokenStream, String> {
    let relative_path = parse_path_literal(input)?;
    let source = MigrationsSource::read(&relative_path)?.to_rust();
    source.parse().map_err(|error| format!("embed_migrations! generated invalid code: {error}"))
}

/// The input must be a single plain string literal such as `"migrations"`.
fn parse_path_literal(input: TokenStream) -> Result<String, String> {
    const USAGE: &str = "expected a string literal path, e.g. embed_migrations!(\"migrations\")";
    let mut tokens = input.into_iter();
    let (Some(proc_macro::TokenTree::Literal(literal)), None) = (tokens.next(), tokens.next()) else {
        return Err(USAGE.to_owned());
    };
    let text = literal.to_string();
    match text.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) {
        Some(path) if !path.contains('\\') => Ok(path.to_owned()),
        _ => Err(USAGE.to_owned()),
    }
}

fn compile_error(message: &str) -> TokenStream {
    format!("::core::compile_error!({message:?})").parse().expect("a compile_error! call is valid code")
}

/// A migrations directory as the macro reads it: the migration directories
/// and `releases.toml`, checked against each other.
struct MigrationsSource {
    directory: PathBuf,
    releases_path: PathBuf,
    migrations: Vec<MigrationDirectory>,
    releases: ReleasesFile,
}

impl MigrationsSource {
    /// Read `relative_path` (relative to the crate's `Cargo.toml`).
    fn read(relative_path: &str) -> Result<Self, String> {
        let manifest_directory =
            std::env::var("CARGO_MANIFEST_DIR").map_err(|_| "CARGO_MANIFEST_DIR is not set".to_owned())?;
        let directory = Path::new(&manifest_directory).join(relative_path);
        let migrations = scan_migrations_directory(&directory).map_err(|error| error.to_string())?;
        let releases_path = directory.join(RELEASES_FILE);
        if !releases_path.is_file() {
            return Err(format!(
                "{relative_path}/{RELEASES_FILE} is missing; it lists the releases every migration belongs to"
            ));
        }
        let releases = ReleasesFile::read(&releases_path).map_err(|error| error.to_string())?;
        let source = MigrationsSource { directory, releases_path, migrations, releases };
        source.check_listed()?;
        Ok(source)
    }

    /// Every listed migration has a directory and every directory is listed.
    /// The full release tree is validated when the catalog is built.
    fn check_listed(&self) -> Result<(), String> {
        let listed: Vec<(&str, &str)> = self
            .releases
            .releases
            .iter()
            .flat_map(|release| release.migrations.iter().map(|id| (release.name.as_str(), id.as_str())))
            .chain(self.releases.development.migrations.iter().map(|id| ("development", id.as_str())))
            .collect();
        let mut problems = Vec::new();
        for (release, id) in &listed {
            if !self.migrations.iter().any(|migration| migration.migration_id == *id) {
                problems.push(format!("release {release} lists `{id}`, but there is no such migration directory"));
            }
        }
        for migration in &self.migrations {
            if !listed.iter().any(|(_, id)| *id == migration.migration_id) {
                problems.push(format!(
                    "migration directory `{}` is not listed in any release of {RELEASES_FILE}",
                    migration.migration_id
                ));
            }
        }
        if problems.is_empty() {
            return Ok(());
        }
        Err(format!("{RELEASES_FILE} and the migration directories disagree:\n  - {}", problems.join("\n  - ")))
    }

    /// The `EmbeddedMigrations` expression.
    fn to_rust(&self) -> String {
        let migrations: Vec<String> = self.migrations.iter().map(migration_rust).collect();
        format!(
            "{{ const _: &[&str] = &[{}]; ::sqlx_schema::EmbeddedMigrations {{ \
             source_directory: {:?}, migrations: &[{}], releases: &[{}], satisfies: &[{}] }} }}",
            self.tracked_files_rust(),
            absolute(&self.directory).display().to_string(),
            migrations.join(", "),
            self.releases_rust(),
            self.satisfies_rust(),
        )
    }

    /// `include_str!` of releases.toml and every migration.toml, unused but
    /// making Cargo rebuild when one of them changes.
    fn tracked_files_rust(&self) -> String {
        std::iter::once(self.releases_path.clone())
            .chain(self.migrations.iter().filter_map(|migration| migration.manifest_path.clone()))
            .map(|path| format!("::core::include_str!({:?})", absolute(&path).display().to_string()))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn releases_rust(&self) -> String {
        let mut definitions: Vec<String> = self
            .releases
            .releases
            .iter()
            .map(|release| {
                let parent =
                    release.parent.as_ref().map_or_else(|| "None".to_owned(), |parent| format!("Some({parent:?})"));
                format!(
                    "::sqlx_schema::ReleaseDefinition::released({:?}, {parent}, {})",
                    release.name,
                    string_list(&release.migrations)
                )
            })
            .collect();
        definitions.push(format!(
            "::sqlx_schema::ReleaseDefinition::development({:?}, {})",
            self.releases.development.parent,
            string_list(&self.releases.development.migrations)
        ));
        definitions.join(", ")
    }

    fn satisfies_rust(&self) -> String {
        self.releases
            .satisfies
            .iter()
            .map(|link| {
                format!(
                    "::sqlx_schema::Satisfies {{ applied_migration: {:?}, makes_unnecessary: {:?} }}",
                    link.applied_migration, link.makes_unnecessary
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// One `EmbeddedMigration` expression.
fn migration_rust(migration: &MigrationDirectory) -> String {
    let manifest = migration.manifest.as_ref();
    let depends_on: Vec<String> = manifest
        .iter()
        .flat_map(|manifest| &manifest.depends_on)
        .map(|dependency| {
            format!(
                "::sqlx_schema::DeclaredDependency {{ migration: {:?}, reason: {:?} }}",
                dependency.migration, dependency.reason
            )
        })
        .collect();
    let copy_of = manifest
        .and_then(|manifest| manifest.copy_of.as_ref())
        .map_or_else(|| "None".to_owned(), |original| format!("Some({original:?})"));
    format!(
        "::sqlx_schema::EmbeddedMigration {{ id: {:?}, up: {}, down: {}, depends_on: &[{}], copy_of: {copy_of} }}",
        migration.migration_id,
        direction_source(&migration.up),
        direction_source(&migration.down),
        depends_on.join(", "),
    )
}

fn string_list(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| format!("{item:?}")).collect();
    format!("&[{}]", quoted.join(", "))
}

fn direction_source(files: &DirectionFilePaths) -> String {
    let list = |paths: &std::collections::BTreeMap<u32, PathBuf>| {
        paths.values().map(|path| sql_file_source(path)).collect::<Vec<_>>().join(", ")
    };
    let abort =
        files.abort.as_deref().map_or_else(|| "None".to_owned(), |path| format!("Some({})", sql_file_source(path)));
    format!(
        "::sqlx_schema::DirectionFiles {{ pre: &[{}], post: &[{}], abort: {abort} }}",
        list(&files.pre),
        list(&files.post),
    )
}

fn sql_file_source(path: &Path) -> String {
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    let absolute = absolute(path);
    format!(
        "::sqlx_schema::SqlFile {{ file_name: {file_name:?}, sql: ::core::include_str!({:?}) }}",
        absolute.display().to_string()
    )
}

/// `path` made absolute and canonical, without the `\\?\` prefix Windows
/// adds to canonical paths (`\\?\C:\...` becomes `C:\...`): the path ends
/// up in messages and in `include_str!`, which both read better without it.
/// Network paths (`\\?\UNC\...`) keep the prefix.
fn absolute(path: &Path) -> PathBuf {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let text = canonical.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => canonical,
    }
}
