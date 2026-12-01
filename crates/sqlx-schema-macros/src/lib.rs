//! The `catalog!` and `embed_migrations!` macros of `sqlx-schema`.
//!
//! Use them through `sqlx_schema::catalog!` and `sqlx_schema::embed_migrations!`;
//! this crate exists only because procedural macros must live in a crate of
//! their own. Its only dependency is `sqlx-schema-layout`, which reads the
//! files.
//!
//! Both read a migration set at compile time (the settings file and the
//! migration folders) and include every SQL file via `include_str!`.
//! `embed_migrations!` expands to a `sqlx_schema::EmbeddedMigrations`;
//! `catalog!` also finds each migration's code file (`src/migrations/m<id>.rs`)
//! and defines the crate's catalog: `EMBEDDED_MIGRATIONS`,
//! `MIGRATION_DEFINITIONS`, `CATALOG_DEFINITION` and `catalog()`, which
//! returns the validated catalog or its `CatalogError`. The layout they
//! expect:
//!
//! ```text
//! <crate>/
//!   sqlx-schema.toml          settings and release tree
//!   migrations/
//!     rel/R2/0004_split_name/
//!       up.pre.sql            pre phase of the up direction
//!       up.pre.2.sql          more pre files, each committing on its own, in order of their number
//!       up.post.sql           post phase (optional)
//!       up.abort.sql          undoes the up pre phase when a half-done migration is aborted (optional)
//!       down.pre.sql          the same for the down direction (optional)
//!     dev/0010_add_phone/     development migrations
//!   src/migrations/
//!     mod.rs                  pub mod m0004_split_name;
//!     m0004_split_name.rs     pub const EXECUTION: sqlx_schema::Execution = ...;
//! ```
//!
//! An unnumbered pre or post file counts as number 1. Anything that does not
//! fit the layout is a compile error: a misnamed SQL file must never be
//! silently ignored.

use std::path::{Path, PathBuf};

use proc_macro::TokenStream;

use sqlx_schema_layout::code::{CodeDirectory, declared_module};
use sqlx_schema_layout::files::DirectionFilePaths;
use sqlx_schema_layout::{MigrationDirectory, MigrationTree, MigrationsLayout, NamingScheme, Settings};

/// Embed the crate's migration set: the settings file (`sqlx-schema.toml`)
/// and every migration in the migrations folder (`migrations/`), whose
/// names the crate's `Cargo.toml` may change:
///
/// ```toml
/// [package.metadata.sqlx-schema]
/// settings = "db/schema.toml"
/// migrations = "db/migrations"
/// ```
///
/// ```text
/// pub static EMBEDDED_MIGRATIONS: sqlx_schema::EmbeddedMigrations = sqlx_schema::embed_migrations!();
/// ```
///
/// For a migration set that is not at the crate root, name its folder
/// (relative to the crate's `Cargo.toml`), which then holds
/// `sqlx-schema.toml` and `migrations/`: `embed_migrations!("db")`.
///
/// Fails to compile when the settings file is missing or malformed, a file
/// name breaks the layout, a migration id does not follow the naming scheme,
/// or a release folder is not a release of the settings file. The checksums
/// the settings file records for released migrations are embedded too, and
/// building the catalog compares them with the migrations (which needs their
/// execution modes, given in Rust).
///
/// Edits of existing files trigger a rebuild on their own. Cargo cannot see
/// *new* files, so add a `build.rs` containing
/// `println!("cargo:rerun-if-changed=migrations");`.
#[proc_macro]
pub fn embed_migrations(input: TokenStream) -> TokenStream {
    match expand(input) {
        Ok(output) => output,
        Err(message) => compile_error(&message),
    }
}

fn expand(input: TokenStream) -> Result<TokenStream, String> {
    let set_directory = parse_optional_path_literal(input)?;
    let source = MigrationsSource::read(set_directory.as_deref())?.to_rust();
    source.parse().map_err(|error| format!("embed_migrations! generated invalid code: {error}"))
}

/// Define the crate's migration catalog: [`embed_migrations!`] plus each
/// migration's Rust code, found by name in `src/migrations/`:
///
/// ```text
/// src/migrations/mod.rs                     pub mod m0004_split_name;
/// src/migrations/m0004_split_name.rs        pub const EXECUTION: sqlx_schema::Execution = ...;
/// ```
///
/// A migration whose code file `m<id>.rs` (or `m<id>/mod.rs`) exists runs as
/// its `EXECUTION` says, and the file's text is part of its checksum; the
/// others run in one transaction without code. A code file without its
/// migration, or one not declared in `src/migrations/mod.rs`, is a compile
/// error. Expands to the items `EMBEDDED_MIGRATIONS`,
/// `MIGRATION_DEFINITIONS`, `CATALOG_DEFINITION` and `catalog()`, which
/// builds the catalog once and returns it, or the catalog's problems when it
/// is invalid (a unit test that calls it catches that first).
///
/// ```text
/// sqlx_schema::catalog!();
/// pub mod migrations;
/// ```
///
/// Takes the same optional argument as [`embed_migrations!`].
#[proc_macro]
pub fn catalog(input: TokenStream) -> TokenStream {
    match expand_catalog(input) {
        Ok(output) => output,
        Err(message) => compile_error(&message),
    }
}

fn expand_catalog(input: TokenStream) -> Result<TokenStream, String> {
    let set_directory = parse_optional_path_literal(input)?;
    let source = MigrationsSource::read(set_directory.as_deref())?;
    let code_files = source.code_files()?;
    let embedded = source.to_rust();
    let definitions: Vec<String> = code_files
        .iter()
        .map(|(id, path)| {
            format!(
                "::sqlx_schema::MigrationDefinition {{ code_source: ::core::option::Option::Some({}), \
                 ..crate::migrations::m{id}::EXECUTION.definition({id:?}) }}",
                code_source_rust(path)
            )
        })
        .collect();
    let rust = format!(
        "/// Every migration of the crate's migration set and the release tree, embedded at compile time.\n\
         pub static EMBEDDED_MIGRATIONS: ::sqlx_schema::EmbeddedMigrations = {embedded};\n\
         /// How the migrations with a code file in `src/migrations/` run.\n\
         pub static MIGRATION_DEFINITIONS: &[::sqlx_schema::MigrationDefinition] = &[{}];\n\
         /// Everything the crate declares about its migrations; [`catalog`] validates it.\n\
         pub const CATALOG_DEFINITION: ::sqlx_schema::CatalogDefinition = ::sqlx_schema::CatalogDefinition {{ \
             embedded: EMBEDDED_MIGRATIONS, migration_definitions: MIGRATION_DEFINITIONS }};\n\
         /// The validated catalog, built once.\n\
         ///\n\
         /// # Errors\n\
         /// The catalog's problems when it is invalid (every call returns them); a unit test that calls it \
         /// catches that before anything ships.\n\
         pub fn catalog() -> ::core::result::Result<::std::sync::Arc<::sqlx_schema::MigrationCatalog>, ::sqlx_schema::CatalogError> {{\n\
             static CATALOG: ::std::sync::OnceLock<::core::result::Result<::std::sync::Arc<::sqlx_schema::MigrationCatalog>, ::sqlx_schema::CatalogError>> = \
                 ::std::sync::OnceLock::new();\n\
             CATALOG.get_or_init(|| ::sqlx_schema::MigrationCatalog::build(CATALOG_DEFINITION).map(::std::sync::Arc::new)).clone()\n\
         }}",
        definitions.join(", ")
    );
    rust.parse().map_err(|error| format!("catalog! generated invalid code: {error}"))
}

/// Nothing, or a single plain string literal such as `"db"`.
fn parse_optional_path_literal(input: TokenStream) -> Result<Option<String>, String> {
    const USAGE: &str = "expected nothing, or the folder of the migration set as a string literal, \
                         e.g. embed_migrations!() or embed_migrations!(\"db\")";
    let mut tokens = input.into_iter();
    let literal = match (tokens.next(), tokens.next()) {
        (None, _) => return Ok(None),
        (Some(proc_macro::TokenTree::Literal(literal)), None) => literal,
        _ => return Err(USAGE.to_owned()),
    };
    let text = literal.to_string();
    match text.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) {
        Some(path) if !path.contains('\\') => Ok(Some(path.to_owned())),
        _ => Err(USAGE.to_owned()),
    }
}

fn compile_error(message: &str) -> TokenStream {
    // A Debug-formatted string is always a valid literal, so this parses.
    format!("::core::compile_error!({message:?})").parse().unwrap_or_default()
}

/// A migration set as the macro reads it.
struct MigrationsSource {
    layout: MigrationsLayout,
    settings: Settings,
    tree: MigrationTree,
}

impl MigrationsSource {
    /// The code files in `src/migrations/` (`m<id>.rs` or `m<id>/mod.rs`) by
    /// migration id. Refuses a code file without its migration, and one the
    /// module file (`src/migrations/mod.rs` or `src/migrations.rs`) does not
    /// declare.
    fn code_files(&self) -> Result<Vec<(String, PathBuf)>, String> {
        let code = CodeDirectory::in_crate(&self.layout.crate_directory);
        let Ok(entries) = std::fs::read_dir(&code.directory) else { return Ok(Vec::new()) };
        let module_file = code.module_file();
        let module_text = module_file
            .is_file()
            .then(|| std::fs::read_to_string(&module_file))
            .transpose()
            .map_err(|error| error.to_string())?;
        let mut files = Vec::new();
        let mut problems = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let module = name.strip_suffix(".rs").unwrap_or(&name);
            let path = if entry.path().is_dir() { entry.path().join("mod.rs") } else { entry.path() };
            // Only `m` followed by a migration id names a migration's code;
            // other modules (helpers) are the crate's business.
            let Some(id) = module.strip_prefix('m').filter(|id| id.starts_with(|c: char| c.is_ascii_digit())) else {
                continue;
            };
            if (!name.ends_with(".rs") && !entry.path().is_dir()) || !path.is_file() {
                continue;
            }
            if self.tree.find(id).is_none() {
                problems.push(format!("src/migrations/{name} is the code of migration {id}, which does not exist"));
                continue;
            }
            let declared = module_text.as_deref().is_some_and(|text| declares_module(text, module));
            if !declared {
                problems.push(format!(
                    "src/migrations/{name} is not declared; add `pub mod {module};` to src/migrations/mod.rs"
                ));
                continue;
            }
            files.push((id.to_owned(), path));
        }
        if !problems.is_empty() {
            problems.sort();
            return Err(format!("the migrations' code files have problems:\n  - {}", problems.join("\n  - ")));
        }
        files.sort();
        Ok(files)
    }
}

/// The text the checksum covers for the code at `path`: the file, or for a
/// code folder (`m<id>/mod.rs`, e.g. a merged migration with the originals'
/// code as submodules) every `.rs` file in it, each headed by its path in the
/// folder, in path order, so editing any of them changes the checksum.
fn code_source_rust(path: &Path) -> String {
    let folder = path.parent().filter(|_| path.file_name().is_some_and(|name| name == "mod.rs"));
    let files = CodeDirectory::checksummed_files(folder.unwrap_or(path));
    let parts: Vec<String> = files
        .iter()
        .map(|(header, file)| match header {
            Some(header) => format!("{header:?}, ::core::include_str!({:?})", path_text(file)),
            None => format!("::core::include_str!({:?})", path_text(file)),
        })
        .collect();
    if folder.is_none() {
        return parts.concat();
    }
    format!("::core::concat!({})", parts.join(", "))
}

/// Whether `module_text` declares `mod <module>` (with any visibility).
fn declares_module(module_text: &str, module: &str) -> bool {
    module_text.lines().any(|line| declared_module(line) == Some(module))
}

impl MigrationsSource {
    /// Read the set of the crate being compiled (or in `set_directory` inside it).
    fn read(set_directory: Option<&str>) -> Result<Self, String> {
        let crate_directory =
            std::env::var("CARGO_MANIFEST_DIR").map_err(|_| "CARGO_MANIFEST_DIR is not set".to_owned())?;
        let crate_directory = absolute(Path::new(&crate_directory));
        let (layout, settings) = MigrationsLayout::locate_set(&crate_directory, set_directory.map(Path::new))
            .map_err(|error| error.to_string())?;
        let tree = layout.scan(&settings).map_err(|error| error.to_string())?;
        Ok(MigrationsSource { layout, settings, tree })
    }

    /// The `EmbeddedMigrations` expression.
    fn to_rust(&self) -> String {
        let migrations: Vec<String> =
            self.tree.migrations().map(|(_, migration)| self.migration_rust(migration)).collect();
        format!(
            "{{ const _: &str = ::core::include_str!({:?}); ::sqlx_schema::EmbeddedMigrations {{ \
             source: ::core::option::Option::Some({}), migrations: &[{}], releases: &[{}], satisfies: &[{}], \
             released_checksums: ::core::option::Option::Some(&[{}]), squashed: &[{}] }} }}",
            path_text(&self.layout.settings_path()),
            self.source_rust(),
            migrations.join(", "),
            self.releases_rust(),
            self.satisfies_rust(),
            self.checksums_rust(),
            self.squashed_rust(),
        )
    }

    /// What squashed and baseline migrations replaced.
    fn squashed_rust(&self) -> String {
        self.settings
            .squashed
            .iter()
            .map(|record| {
                let replaced = match &record.replaced {
                    sqlx_schema_layout::ReplacedMigrations::Hash(hash) => {
                        format!("::sqlx_schema::ReplacedSet::Hash({hash:?})")
                    }
                    sqlx_schema_layout::ReplacedMigrations::Migrations(entries) => {
                        let entries: Vec<String> = entries
                            .iter()
                            .map(|entry| {
                                format!(
                                    "::sqlx_schema::ReleasedChecksum {{ migration: {:?}, checksum: {:?} }}",
                                    entry.migration, entry.checksum
                                )
                            })
                            .collect();
                        format!("::sqlx_schema::ReplacedSet::Migrations(&[{}])", entries.join(", "))
                    }
                };
                let optional = |text: &Option<String>| {
                    text.as_ref().map_or_else(
                        || "::core::option::Option::None".to_owned(),
                        |text| format!("::core::option::Option::Some({text:?})"),
                    )
                };
                format!(
                    "::sqlx_schema::Squashed {{ migration: {:?}, replaced: {replaced}, squash: {}, checksum: {} }}",
                    record.migration,
                    optional(&record.squash),
                    optional(&record.checksum)
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn source_rust(&self) -> String {
        let naming = match self.layout.naming {
            NamingScheme::Sequence => "Sequence",
            NamingScheme::Timestamp => "Timestamp",
        };
        format!(
            "::sqlx_schema::EmbeddedSource {{ crate_directory: {:?}, settings_file: {:?}, \
             migrations_directory: {:?}, released_folder: {:?}, development_folder: {:?}, \
             naming: ::sqlx_schema::layout::NamingScheme::{naming} }}",
            path_text(&self.layout.crate_directory),
            portable_relative(&self.layout.settings_file),
            portable_relative(&self.layout.migrations_directory),
            self.layout.released_directory,
            self.layout.development_directory,
        )
    }

    fn releases_rust(&self) -> String {
        let ids = |migrations: &[MigrationDirectory]| {
            let quoted: Vec<String> =
                migrations.iter().map(|migration| format!("{:?}", migration.migration_id)).collect();
            format!("&[{}]", quoted.join(", "))
        };
        let mut definitions: Vec<String> = self
            .settings
            .releases
            .iter()
            .zip(&self.tree.releases)
            .map(|(release, folder)| {
                let parent =
                    release.parent.as_ref().map_or_else(|| "None".to_owned(), |parent| format!("Some({parent:?})"));
                let expected_schema = folder.expected_schema.as_ref().map_or_else(String::new, |files| {
                    let (path, format) = &files.schema;
                    let format = match format {
                        sqlx_schema_layout::SchemaFileFormat::Json => "Json",
                        sqlx_schema_layout::SchemaFileFormat::Yaml => "Yaml",
                    };
                    let sql = files.sql.as_ref().map_or_else(
                        || "::core::option::Option::None".to_owned(),
                        |sql| format!("::core::option::Option::Some(::core::include_str!({:?}))", path_text(sql)),
                    );
                    format!(
                        ".with_expected_schema(::sqlx_schema::ExpectedSchema {{ \
                         format: ::sqlx_schema::schema::SchemaFormat::{format}, \
                         text: ::core::include_str!({:?}), sql: {sql} }})",
                        path_text(path)
                    )
                });
                format!(
                    "::sqlx_schema::ReleaseDefinition::released({:?}, {parent}, {}){expected_schema}",
                    release.name,
                    ids(&folder.migrations)
                )
            })
            .collect();
        definitions.push(match &self.settings.development_parent {
            Some(parent) => {
                format!("::sqlx_schema::ReleaseDefinition::development({parent:?}, {})", ids(&self.tree.development))
            }
            None => format!("::sqlx_schema::ReleaseDefinition::first_development({})", ids(&self.tree.development)),
        });
        definitions.join(", ")
    }

    fn satisfies_rust(&self) -> String {
        self.settings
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

    /// The recorded checksums; the catalog compares them with the
    /// migrations (their execution modes are Rust code, not visible here).
    fn checksums_rust(&self) -> String {
        self.settings
            .checksums()
            .map(|entry| {
                format!(
                    "::sqlx_schema::ReleasedChecksum {{ migration: {:?}, checksum: {:?} }}",
                    entry.migration, entry.checksum
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// One `EmbeddedMigration` expression.
    fn migration_rust(&self, migration: &MigrationDirectory) -> String {
        let id = &migration.migration_id;
        let depends_on: Vec<String> = self
            .settings
            .dependencies_of(id)
            .iter()
            .map(|dependency| {
                format!(
                    "::sqlx_schema::DeclaredDependency {{ migration: {:?}, reason: {:?} }}",
                    dependency.migration, dependency.reason
                )
            })
            .collect();
        let copy_of =
            self.settings.original_of(id).map_or_else(|| "None".to_owned(), |original| format!("Some({original:?})"));
        format!(
            "::sqlx_schema::EmbeddedMigration {{ id: {id:?}, up: {}, down: {}, depends_on: &[{}], copy_of: {copy_of} }}",
            direction_source(&migration.up),
            direction_source(&migration.down),
            depends_on.join(", "),
        )
    }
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
    format!("::sqlx_schema::SqlFile {{ file_name: {file_name:?}, sql: ::core::include_str!({:?}) }}", path_text(path))
}

/// `path` (absolute) as text for `include_str!` and messages.
fn path_text(path: &Path) -> String {
    absolute(path).display().to_string()
}

/// A path relative to the crate with `/` separators, the same on every system.
fn portable_relative(path: &Path) -> String {
    path.components().map(|component| component.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A crate with one development migration and the given code files.
    fn source_with_code_files(name: &str, files: &[(&str, &str)]) -> (PathBuf, MigrationsSource) {
        let crate_directory = std::env::temp_dir().join(format!("sqlx_schema_macros_{}_{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&crate_directory);
        let write = |relative: &str, text: &str| {
            let path = crate_directory.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("sqlx-schema.toml", "[releases.R1]\n[development]\nparent = \"R1\"\n");
        write("migrations/dev/0001_a/up.pre.sql", "SELECT 1;\n");
        for (relative, text) in files {
            write(relative, text);
        }
        let (layout, settings) = MigrationsLayout::locate(&crate_directory).unwrap();
        let tree = layout.scan(&settings).unwrap();
        (crate_directory, MigrationsSource { layout, settings, tree })
    }

    #[test]
    fn code_files_are_found_by_name_and_must_be_declared() {
        let (directory, source) = source_with_code_files(
            "found",
            &[
                ("src/migrations/mod.rs", "//! Code.\npub mod m0001_a;\nmod helpers;\n"),
                ("src/migrations/m0001_a.rs", "pub const EXECUTION: () = ();\n"),
                ("src/migrations/helpers.rs", "\n"),
            ],
        );
        let files = source.code_files().unwrap();
        let _ = std::fs::remove_dir_all(&directory);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "0001_a");
    }

    #[test]
    fn a_code_file_without_its_migration_or_declaration_is_refused() {
        let (directory, source) = source_with_code_files(
            "refused",
            &[
                ("src/migrations/mod.rs", "pub mod m0009_gone;\n"),
                ("src/migrations/m0009_gone.rs", "\n"),
                ("src/migrations/m0001_a/mod.rs", "\n"),
            ],
        );
        let error = source.code_files().unwrap_err();
        let _ = std::fs::remove_dir_all(&directory);
        assert!(
            error.contains("src/migrations/m0009_gone.rs is the code of migration 0009_gone, which does not exist"),
            "{error}"
        );
        assert!(error.contains("src/migrations/m0001_a is not declared; add `pub mod m0001_a;`"), "{error}");
    }

    #[test]
    fn module_declarations_are_recognised() {
        for text in ["pub mod m1;", "mod m1;", "pub(crate) mod m1;", "  pub mod m1 {", "mod   m1 ;"] {
            assert!(declares_module(text, "m1"), "{text}");
        }
        for text in ["pub mod m10;", "// pub mod m1;", "use m1;"] {
            assert!(!declares_module(text, "m1"), "{text}");
        }
    }

    #[test]
    fn the_checksum_of_a_code_folder_covers_every_file_in_it() {
        let (directory, _) = source_with_code_files(
            "folder",
            &[
                ("src/migrations/m0001_a/mod.rs", "pub mod m0000_x;\n"),
                ("src/migrations/m0001_a/m0000_x.rs", "// the original's code\n"),
            ],
        );
        let file = code_source_rust(&directory.join("src/migrations/m0001_a/m0000_x.rs"));
        let folder = code_source_rust(&directory.join("src/migrations/m0001_a/mod.rs"));
        let _ = std::fs::remove_dir_all(&directory);
        assert!(file.starts_with("::core::include_str!("), "{file}");
        assert!(folder.starts_with("::core::concat!(\"// file: m0000_x.rs\\n\", ::core::include_str!("), "{folder}");
        assert!(folder.contains("\"// file: mod.rs\\n\", ::core::include_str!("), "{folder}");
    }
}
