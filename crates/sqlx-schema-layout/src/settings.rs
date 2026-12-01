//! The settings file of a migration set (`sqlx-schema.toml` by default): the
//! one file besides the SQL. Folders say which migrations belong to which
//! release (see [`crate::tree`]); this file holds what folders cannot.
//!
//! ```toml
//! naming = "sequence"               # or "timestamp"; how migration ids start
//! released_folder = "rel"           # folder of the released migrations
//! development_folder = "dev"        # folder of the development migrations
//! migrations_binary = "migrations"  # the binary the `sqlx-schema` command runs
//!
//! [schema]                          # each release's expected schema (written by `release cut`)
//! format = "json"                   # or "yaml"
//! sql = true                        # also write schema.sql, for review
//! schemas = ["app"]                 # compare only these schemas (default: every user schema)
//!
//! # Releases in the order they were released. Names are free-form.
//! [releases.R1]
//! [releases.R1.checksums]           # recorded when the release was cut
//! 0001_create_person = "75f5…"
//!
//! [releases."1.1.0"]
//! parent = "R1"
//! [releases."1.1.0".checksums]
//! 0002_add_email = "4cb9…"
//!
//! [development]                     # what the development folder builds on
//! parent = "1.1.0"
//!
//! [dependencies]                    # what the SQL does not show, with a reason
//! 0005_normalize_names = [{ on = "0004_split_name", reason = "the code reads first_name" }]
//!
//! [satisfies]                       # a migration and the one whose being applied makes it unnecessary
//! 0008_lowercase_email = "0007_lowercase_email"
//!
//! [copies]                          # backport copies and their originals
//! 0012_display_names = "0010_display_names"
//!
//! [squashed]                        # what squashed and baseline migrations replaced
//! 0010_squashed = { replaced = { 0010_a = "9f86…", 0011_b = "3c2a…" }, squash = "77d0…" }
//! 0001_baseline = { hash = "5e1b…" }
//! # records whose migration a later squash replaced too (named: its checksum; hash: keyed by its
//! # token), with the fingerprint of that squash; once no record of it is left, they go
//! 0008_first_squash = { replaced = { 0008_c = "1b4f…" }, squash = "a1e9…", checksum = "c0de…", squashed_into = "77d0…", development = true }
//! 3f1c…(64 hex digits) = { hash = "90ab…", squashed_into = "77d0…" }
//! ```
//!
//! The file is checked for shape here; the release tree itself (parents,
//! cycles, migrations named that do not exist) is validated when
//! `sqlx-schema` builds its catalog.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value, value};

use crate::naming::NamingScheme;
use crate::problems::Problems;

/// Default name of the settings file, at the root of the crate.
pub const SETTINGS_FILE: &str = "sqlx-schema.toml";
/// Default name of the migrations folder, at the root of the crate.
pub const MIGRATIONS_DIRECTORY: &str = "migrations";
/// Default name of the folder of released migrations, in the migrations folder.
pub const RELEASED_DIRECTORY: &str = "rel";
/// Default name of the folder of development migrations, in the migrations folder.
pub const DEVELOPMENT_DIRECTORY: &str = "dev";
/// The name of the development work in commands (`--to development`); no
/// release may have it.
pub const DEVELOPMENT_RELEASE_NAME: &str = "development";

/// A dependency declared by hand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclaredDependency {
    /// The migration that must run first.
    pub migration: String,
    /// Why: kept for reviewers, and shown when a release selection pulls the
    /// dependency in.
    pub reason: String,
}

/// Once `applied_migration` ran, `makes_unnecessary` never runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SatisfiesEntry {
    /// The migration whose being applied makes the other unnecessary.
    pub applied_migration: String,
    /// The migration every upgrade then skips.
    pub makes_unnecessary: String,
}

/// The checksum of a released migration, recorded when its release was cut:
/// the same value as `migration_state.checksum`, as 64 lowercase hex digits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChecksumEntry {
    /// The released migration.
    pub migration: String,
    /// Its checksum (SHA-256, lowercase hex).
    pub checksum: String,
}

/// One migration in a version: SHA-256 over its length-prefixed id and
/// checksum, as 64 lowercase hex digits. A squash record that outlived its
/// migration (squashed again) and is recorded as `hash` is keyed by it, so
/// it does not name the migration.
pub fn migration_token(id: &str, checksum: &str) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update((id.len() as u64).to_le_bytes());
    hasher.update(id.as_bytes());
    hasher.update((checksum.len() as u64).to_le_bytes());
    hasher.update(checksum.as_bytes());
    hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Whether `text` is a checksum as the settings file records it: 64
/// lowercase hex digits.
pub fn is_valid_checksum(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// A shipped release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseSettings {
    /// Unique name, free-form (`R2`, `1.4.0`, `2026.11`), usable as a folder name.
    pub name: String,
    /// The release it builds on; `None` only for the root.
    pub parent: Option<String>,
    /// The checksum of each of its migrations, recorded when it was cut.
    pub checksums: Vec<ChecksumEntry>,
}

/// The dependencies declared for one migration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationDependencies {
    /// The migration that needs them.
    pub migration: String,
    /// What it needs, beyond what the SQL analysis finds.
    pub depends_on: Vec<DeclaredDependency>,
}

/// A backport copy and its original: the copy runs with the original's
/// execution modes and code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyEntry {
    /// The copy.
    pub copy: String,
    /// The migration it copies.
    pub original: String,
}

/// What a squashed migration replaced, as recorded in `[squashed]`, so a
/// database that ran the replaced migrations is recognised.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplacedMigrations {
    /// One fingerprint (SHA-256 over the sorted (id, checksum) pairs of the
    /// replaced migrations): reveals no names, SQL or count.
    Hash(String),
    /// Each replaced migration with its checksum: better error messages,
    /// at the cost of naming them.
    Migrations(Vec<ChecksumEntry>),
}

/// A squashed (or baseline) migration and what it replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SquashRecord {
    /// The migration that replaced others.
    pub migration: String,
    /// What it replaced.
    pub replaced: ReplacedMigrations,
    /// For a named record: the fingerprint of everything its squash
    /// replaced (all its merged migrations together), which `release cut`
    /// records in its place, so the merged migrations of one squash stay
    /// recognisable together and those of another squash apart.
    pub squash: Option<String>,
    /// For a named record that outlived its migration (a later squash
    /// replaced that one too): the migration's checksum. A `hash` record
    /// that outlived its migration is keyed by the migration's token instead.
    pub checksum: Option<String>,
    /// For a record that outlived its migration: the fingerprint of the
    /// squash that replaced that migration (the `squash` of its named
    /// records, or the `hash` of its hash records). Once no record left takes
    /// what it produces (see [`Settings::stale_squash_records`]: its
    /// migrations were retired, or squashed again with nothing recorded),
    /// the record leads nowhere, and [`SettingsEditor::finish`] removes it.
    pub squashed_into: Option<String>,
    /// A record that outlived its migration during the development not yet
    /// released (`development = true`): the next `release cut` converts it
    /// with the released migrations' records, and leaves those of earlier
    /// releases alone.
    pub in_development: bool,
}

impl SquashRecord {
    /// Whether a later squash replaced this record's migration too: the
    /// record stays, so databases that ran what it replaced are followed
    /// through both squashes.
    pub fn outlived_its_migration(&self) -> bool {
        self.checksum.is_some() || is_valid_checksum(&self.migration)
    }
}

/// How a squash records what it replaced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecordKind {
    /// Nothing: databases that ran the replaced migrations need `stamp`.
    None,
    /// One fingerprint ([`ReplacedMigrations::Hash`]).
    #[default]
    Hash,
    /// The ids with their checksums ([`ReplacedMigrations::Migrations`]).
    HashAndIds,
}

impl RecordKind {
    /// The kind named `text`: `none`, `hash` or `hash+ids`.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "none" => Some(RecordKind::None),
            "hash" => Some(RecordKind::Hash),
            "hash+ids" => Some(RecordKind::HashAndIds),
            _ => None,
        }
    }
}

/// The format of a release's expected schema file. Exhaustive on purpose:
/// the macros convert it with a full match into the runtime's schema format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SchemaFileFormat {
    /// `schema.json` (the default).
    #[default]
    Json,
    /// `schema.yaml`.
    Yaml,
}

impl SchemaFileFormat {
    /// The file's extension: `json` or `yaml`.
    pub fn extension(self) -> &'static str {
        match self {
            SchemaFileFormat::Json => "json",
            SchemaFileFormat::Yaml => "yaml",
        }
    }
}

/// How each release's expected schema is written (`[schema]`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SchemaSettings {
    /// JSON or YAML.
    pub format: SchemaFileFormat,
    /// Also write the schema as SQL (`schema.sql`), for review.
    pub sql: bool,
    /// The schemas compared; empty: every user schema.
    pub schemas: Vec<String>,
}

/// The parsed settings file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// How migration ids start.
    pub naming: NamingScheme,
    /// Folder of the released migrations, inside the migrations folder.
    pub released_directory: String,
    /// Folder of the development migrations, inside the migrations folder.
    pub development_directory: String,
    /// The project's development binary, which the `sqlx-schema` command
    /// line runs for commands that need the project's Rust code.
    pub migrations_binary: Option<String>,
    /// Shipped releases in the order they were released.
    pub releases: Vec<ReleaseSettings>,
    /// The release the development migrations build on (the main head);
    /// `None` before the first release.
    pub development_parent: Option<String>,
    /// Declared dependencies, by migration.
    pub dependencies: Vec<MigrationDependencies>,
    /// Backport links.
    pub satisfies: Vec<SatisfiesEntry>,
    /// Backport copies.
    pub copies: Vec<CopyEntry>,
    /// Squashed and baseline migrations, with what they replaced.
    pub squashed: Vec<SquashRecord>,
    /// How each release's expected schema is written.
    pub schema: SchemaSettings,
}

/// The settings file could not be read or has the wrong shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsError {
    /// What is wrong, one entry per problem.
    pub problems: Problems,
}

impl fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(formatter, "the settings file has problems:")?;
        for problem in &self.problems {
            writeln!(formatter, "  - {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for SettingsError {}

impl SettingsError {
    fn one(problem: impl Into<String>) -> Self {
        SettingsError { problems: Problems::one(problem.into()) }
    }
}

/// What is wrong with `name` as a release name, if anything. Release names
/// are folder names, so they must be portable: no characters Windows refuses
/// (`/ \ : * ? " < > |`, control characters), not `.` or `..`, no trailing
/// dot or space, no Windows device name (`CON`, `NUL`, `COM1`, ...), and not
/// [`DEVELOPMENT_RELEASE_NAME`].
pub fn release_name_problem(name: &str) -> Option<String> {
    folder_name_problem(name, "release name").or_else(|| {
        name.eq_ignore_ascii_case(DEVELOPMENT_RELEASE_NAME)
            .then(|| format!("release name `{name}` is reserved for the development migrations"))
    })
}

/// What is wrong with `name` as a portable folder name, if anything.
fn folder_name_problem(name: &str, what: &str) -> Option<String> {
    if name.is_empty() {
        return Some(format!("a {what} must not be empty"));
    }
    if let Some(character) =
        name.chars().find(|character| r#"/\:*?"<>|"#.contains(*character) || character.is_control())
    {
        return Some(format!(
            "{what} `{}` contains {character:?}, which is not allowed in folder names",
            name.escape_debug()
        ));
    }
    if name == "." || name == ".." || name.ends_with('.') || name.ends_with(' ') || name.starts_with(' ') {
        return Some(format!("{what} `{name}` cannot be a folder name on every system (dots, spaces at the ends)"));
    }
    if is_windows_device_name(name) {
        return Some(format!("{what} `{name}` is a reserved device name on Windows"));
    }
    None
}

/// `CON`, `PRN`, `AUX`, `NUL`, `COM0`-`COM9` and `LPT0`-`LPT9` in any case,
/// also with an extension (`NUL.txt`).
fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end().to_ascii_uppercase();
    match stem.as_bytes() {
        b"CON" | b"PRN" | b"AUX" | b"NUL" => true,
        [b'C', b'O', b'M', digit] | [b'L', b'P', b'T', digit] => digit.is_ascii_digit(),
        _ => false,
    }
}

/// Collects problems while reading the document.
struct Reader {
    problems: Problems,
}

impl Reader {
    fn string(&mut self, item: &Item, context: &str) -> Option<String> {
        match item.as_str() {
            Some(text) => Some(text.to_owned()),
            None => {
                self.problems.push(format!("{context} must be a string"));
                None
            }
        }
    }

    fn table<'document>(&mut self, document: &'document DocumentMut, key: &str) -> Option<&'document Table> {
        let item = document.get(key)?;
        match item.as_table() {
            Some(table) => Some(table),
            None => {
                self.problems.push(format!("`{key}` must be a [{key}] table"));
                None
            }
        }
    }

    fn unknown_keys<'key>(&mut self, keys: impl Iterator<Item = &'key str>, known: &[&str], context: &str) {
        for key in keys {
            if !known.contains(&key) {
                self.problems.push(format!("{context}: unknown key `{key}`"));
            }
        }
    }

    fn folder(&mut self, document: &DocumentMut, key: &str, default: &str) -> String {
        let Some(item) = document.get(key) else { return default.to_owned() };
        let Some(name) = self.string(item, &format!("`{key}`")) else { return default.to_owned() };
        if let Some(problem) = folder_name_problem(&name, &format!("`{key}` folder name")) {
            self.problems.push(problem);
        }
        name
    }

    fn release(&mut self, name: &str, item: &Item) -> Option<ReleaseSettings> {
        let context = format!("[releases.{name}]");
        if let Some(problem) = release_name_problem(name) {
            self.problems.push(problem);
        }
        let Some(table) = item.as_table_like() else {
            self.problems.push(format!("{context} must be a table"));
            return None;
        };
        self.unknown_keys(table.iter().map(|(key, _)| key), &["parent", "checksums"], &context);
        let parent = table.get("parent").and_then(|parent| self.string(parent, &format!("{context} `parent`")));
        let mut checksums = Vec::new();
        match table.get("checksums").map(|item| item.as_table_like()) {
            None => {}
            Some(None) => self.problems.push(format!("{context} `checksums` must be a table")),
            Some(Some(entries)) => {
                for (migration, item) in entries.iter() {
                    match item.as_str() {
                        Some(checksum) if is_valid_checksum(checksum) => checksums
                            .push(ChecksumEntry { migration: migration.to_owned(), checksum: checksum.to_owned() }),
                        _ => self.problems.push(format!(
                            "{context}: the checksum of `{migration}` must be a string of 64 lowercase hex digits"
                        )),
                    }
                }
            }
        }
        Some(ReleaseSettings { name: name.to_owned(), parent, checksums })
    }

    fn schema_settings(&mut self, document: &DocumentMut) -> SchemaSettings {
        let mut settings = SchemaSettings::default();
        let Some(table) = self.table(document, "schema") else { return settings };
        self.unknown_keys(table.iter().map(|(key, _)| key), &["format", "sql", "schemas"], "[schema]");
        if let Some(item) = table.get("format") {
            match item.as_str() {
                Some("json") => settings.format = SchemaFileFormat::Json,
                Some("yaml") => settings.format = SchemaFileFormat::Yaml,
                _ => self.problems.push("[schema] `format` must be \"json\" or \"yaml\""),
            }
        }
        if let Some(item) = table.get("sql") {
            match item.as_bool() {
                Some(sql) => settings.sql = sql,
                None => self.problems.push("[schema] `sql` must be true or false"),
            }
        }
        if let Some(item) = table.get("schemas") {
            match item.as_array() {
                Some(array) if array.iter().all(|value| value.as_str().is_some_and(|name| !name.is_empty())) => {
                    settings.schemas = array.iter().filter_map(Value::as_str).map(str::to_owned).collect();
                }
                _ => self.problems.push("[schema] `schemas` must be a list of schema names"),
            }
        }
        settings
    }

    fn dependencies(&mut self, migration: &str, item: &Item) -> MigrationDependencies {
        let context = format!("[dependencies] `{migration}`");
        let mut depends_on = Vec::new();
        let entries: Vec<&dyn toml_edit::TableLike> = match item {
            Item::Value(Value::Array(array)) => array
                .iter()
                .filter_map(Value::as_inline_table)
                .map(|table| table as &dyn toml_edit::TableLike)
                .collect(),
            Item::ArrayOfTables(tables) => tables.iter().map(|table| table as &dyn toml_edit::TableLike).collect(),
            _ => Vec::new(),
        };
        let count = match item {
            Item::Value(Value::Array(array)) => array.len(),
            Item::ArrayOfTables(tables) => tables.len(),
            _ => usize::MAX,
        };
        if count != entries.len() {
            self.problems.push(format!("{context} must be a list of {{ on = \"...\", reason = \"...\" }}"));
        }
        for entry in entries {
            self.unknown_keys(entry.iter().map(|(key, _)| key), &["on", "reason"], &context);
            let text = |key: &str| entry.get(key).and_then(Item::as_str).map(str::trim).filter(|text| !text.is_empty());
            match (text("on"), text("reason")) {
                (Some(on), Some(reason)) => {
                    depends_on.push(DeclaredDependency { migration: on.to_owned(), reason: reason.to_owned() });
                }
                _ => self.problems.push(format!("{context}: every entry needs a non-empty `on` and `reason`")),
            }
        }
        MigrationDependencies { migration: migration.to_owned(), depends_on }
    }
}

fn parse_document(text: &str) -> Result<DocumentMut, SettingsError> {
    text.parse::<DocumentMut>().map_err(|error| SettingsError::one(format!("not valid TOML: {error}")))
}

const TOP_LEVEL_KEYS: &[&str] = &[
    "naming",
    "released_folder",
    "development_folder",
    "development",
    "migrations_binary",
    "releases",
    "dependencies",
    "satisfies",
    "copies",
    "squashed",
    "schema",
];

impl Settings {
    /// Parse the settings file's text, reporting every problem at once.
    pub fn parse(text: &str) -> Result<Self, SettingsError> {
        let document = parse_document(text)?;
        let mut reader = Reader { problems: Problems::new() };
        reader.unknown_keys(document.iter().map(|(key, _)| key), TOP_LEVEL_KEYS, "the file");

        let naming = match document.get("naming") {
            None => NamingScheme::default(),
            Some(item) => match item.as_str().and_then(NamingScheme::parse) {
                Some(naming) => naming,
                None => {
                    reader.problems.push("`naming` must be \"sequence\" or \"timestamp\"");
                    NamingScheme::default()
                }
            },
        };
        let released_directory = reader.folder(&document, "released_folder", RELEASED_DIRECTORY);
        let development_directory = reader.folder(&document, "development_folder", DEVELOPMENT_DIRECTORY);
        if released_directory.eq_ignore_ascii_case(&development_directory) {
            reader.problems.push("the released and development folders must have different names");
        }
        for folder in [&released_directory, &development_directory] {
            if folder.eq_ignore_ascii_case(crate::PROPOSALS_DIRECTORY) {
                reader.problems.push(format!("`{folder}` is the proposals folder; choose another name"));
            }
        }
        let migrations_binary =
            document.get("migrations_binary").and_then(|item| reader.string(item, "`migrations_binary`"));
        // It ends up on cargo's command line: a target name, never an option.
        if let Some(binary) = &migrations_binary {
            let valid = !binary.starts_with('-')
                && !binary.is_empty()
                && binary.chars().all(|character| character.is_ascii_alphanumeric() || "_-".contains(character));
            if !valid {
                reader.problems.push(format!(
                    "`migrations_binary` must be the name of a binary of the crate (letters, digits, `_`, `-`), \
                     not `{}`",
                    binary.escape_debug()
                ));
            }
        }

        let mut releases: Vec<ReleaseSettings> = Vec::new();
        if let Some(table) = reader.table(&document, "releases") {
            for (name, item) in table.iter() {
                if let Some(other) = releases.iter().find(|release| release.name.eq_ignore_ascii_case(name)) {
                    reader.problems.push(format!(
                        "releases `{}` and `{name}` differ only in case, which some systems cannot tell apart",
                        other.name
                    ));
                }
                if let Some(release) = reader.release(name, item) {
                    releases.push(release);
                }
            }
        }

        let development_parent = reader.table(&document, "development").and_then(|table| {
            reader.unknown_keys(table.iter().map(|(key, _)| key), &["parent"], "[development]");
            table.get("parent").and_then(|parent| reader.string(parent, "[development] `parent`"))
        });
        if development_parent.is_none() && !releases.is_empty() {
            reader.problems.push("[development] needs a `parent`: the release the development migrations build on");
        }

        let mut dependencies = Vec::new();
        if let Some(table) = reader.table(&document, "dependencies") {
            for (migration, item) in table.iter() {
                dependencies.push(reader.dependencies(migration, item));
            }
        }

        let mut satisfies = Vec::new();
        if let Some(table) = reader.table(&document, "satisfies") {
            for (unnecessary, item) in table.iter() {
                let context = format!("[satisfies] `{unnecessary}`");
                let applied: Vec<String> = match item {
                    Item::Value(Value::String(text)) => vec![text.value().clone()],
                    Item::Value(Value::Array(array)) if array.iter().all(Value::is_str) => {
                        array.iter().filter_map(Value::as_str).map(str::to_owned).collect()
                    }
                    _ => {
                        reader.problems.push(format!("{context} must be a migration id or a list of them"));
                        Vec::new()
                    }
                };
                satisfies.extend(applied.into_iter().map(|applied_migration| SatisfiesEntry {
                    applied_migration,
                    makes_unnecessary: unnecessary.to_owned(),
                }));
            }
        }

        let mut copies = Vec::new();
        if let Some(table) = reader.table(&document, "copies") {
            for (copy, item) in table.iter() {
                if let Some(original) = reader.string(item, &format!("[copies] `{copy}`")) {
                    copies.push(CopyEntry { copy: copy.to_owned(), original });
                }
            }
        }

        let mut squashed = Vec::new();
        if let Some(table) = reader.table(&document, "squashed") {
            for (migration, item) in table.iter() {
                let context = format!("[squashed] `{migration}`");
                let entry = item.as_table_like();
                let hash = entry.and_then(|entry| entry.get("hash")).and_then(Item::as_str);
                let squash = entry.and_then(|entry| entry.get("squash")).and_then(Item::as_str).map(str::to_owned);
                if squash.as_deref().is_some_and(|squash| !is_valid_checksum(squash)) {
                    reader.problems.push(format!("{context}: `squash` must be 64 lowercase hex digits"));
                }
                let checksum = entry.and_then(|entry| entry.get("checksum")).and_then(Item::as_str).map(str::to_owned);
                let in_development =
                    entry.and_then(|entry| entry.get("development")).and_then(Item::as_bool).unwrap_or(false);
                if checksum.as_deref().is_some_and(|checksum| !is_valid_checksum(checksum)) {
                    reader.problems.push(format!("{context}: `checksum` must be 64 lowercase hex digits"));
                }
                let squashed_into =
                    entry.and_then(|entry| entry.get("squashed_into")).and_then(Item::as_str).map(str::to_owned);
                if squashed_into.as_deref().is_some_and(|squashed_into| !is_valid_checksum(squashed_into)) {
                    reader.problems.push(format!("{context}: `squashed_into` must be 64 lowercase hex digits"));
                }
                let replaced = entry.and_then(|entry| entry.get("replaced")).and_then(Item::as_table_like);
                match (hash, replaced) {
                    (Some(hash), None) if is_valid_checksum(hash) => squashed.push(SquashRecord {
                        migration: migration.to_owned(),
                        replaced: ReplacedMigrations::Hash(hash.to_owned()),
                        squash: None,
                        checksum: None,
                        squashed_into,
                        in_development,
                    }),
                    (None, Some(replaced)) => {
                        let mut entries = Vec::new();
                        for (id, checksum) in replaced.iter() {
                            match checksum.as_str() {
                                Some(checksum) if is_valid_checksum(checksum) => entries
                                    .push(ChecksumEntry { migration: id.to_owned(), checksum: checksum.to_owned() }),
                                _ => reader.problems.push(format!("{context}: the checksum of `{id}` must be 64 lowercase hex digits")),
                            }
                        }
                        squashed.push(SquashRecord {
                            migration: migration.to_owned(),
                            replaced: ReplacedMigrations::Migrations(entries),
                            squash,
                            checksum,
                            squashed_into,
                            in_development,
                        });
                    }
                    _ => reader.problems.push(format!(
                        "{context} must be {{ hash = \"<64 hex digits>\" }} or {{ replaced = {{ <id> = \"<checksum>\", ... }} }}"
                    )),
                }
            }
        }

        let schema = reader.schema_settings(&document);
        let settings = Settings {
            schema,
            naming,
            released_directory,
            development_directory,
            migrations_binary,
            releases,
            development_parent,
            dependencies,
            satisfies,
            copies,
            squashed,
        };
        reader.problems.into_result(settings, |problems| SettingsError { problems })
    }

    /// Read and parse `path`.
    pub fn read(path: &Path) -> Result<Self, SettingsError> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| SettingsError::one(format!("cannot read {}: {error}", path.display())))?;
        Self::parse(&text)
    }

    /// The release called `name`.
    pub fn release(&self, name: &str) -> Option<&ReleaseSettings> {
        self.releases.iter().find(|release| release.name == name)
    }

    /// Every recorded checksum, release by release.
    pub fn checksums(&self) -> impl Iterator<Item = &ChecksumEntry> {
        self.releases.iter().flat_map(|release| &release.checksums)
    }

    /// The dependencies declared for `migration`.
    pub fn dependencies_of(&self, migration: &str) -> &[DeclaredDependency] {
        self.dependencies
            .iter()
            .find(|entry| entry.migration == migration)
            .map_or(&[], |entry| entry.depends_on.as_slice())
    }

    /// What `migration` replaced, when it is a squashed or baseline migration.
    pub fn squash_record(&self, migration: &str) -> Option<&SquashRecord> {
        self.squashed.iter().find(|record| record.migration == migration)
    }

    /// The records that outlived their migration and lead nowhere: no record
    /// left takes what they produce, directly or through other such records,
    /// as the replay of the records does. A named record takes it when it
    /// lists their migration (by id and checksum); a `hash` record when it
    /// belongs to the squash that replaced their migration
    /// ([`SquashRecord::squashed_into`]), since the replay turns a matching
    /// set into every migration of that squash. Records without
    /// `squashed_into` (written before it existed) are always kept.
    pub fn stale_squash_records(&self) -> Vec<&str> {
        // What a record that outlived its migration produces in the replay:
        // that migration's token (a `hash` one is keyed by it).
        let produced = |record: &SquashRecord| match &record.checksum {
            Some(checksum) => migration_token(&record.migration, checksum),
            None => record.migration.clone(),
        };
        // What each record takes: a named record's entries as tokens, or the
        // fingerprint of a `hash` record's squash.
        enum Takes<'record> {
            Tokens(BTreeSet<String>),
            Squash(&'record str),
        }
        let taken_by: Vec<Takes> = self
            .squashed
            .iter()
            .map(|record| match &record.replaced {
                ReplacedMigrations::Migrations(entries) => Takes::Tokens(
                    entries.iter().map(|entry| migration_token(&entry.migration, &entry.checksum)).collect(),
                ),
                ReplacedMigrations::Hash(hash) => Takes::Squash(hash),
            })
            .collect();
        let takes = |taker: &Takes, record: &SquashRecord, token: &str| match taker {
            Takes::Tokens(tokens) => tokens.contains(token),
            Takes::Squash(hash) => record.squashed_into.as_deref() == Some(*hash),
        };
        let tokens: Vec<String> = self.squashed.iter().map(produced).collect();
        let mut alive: Vec<bool> = self.squashed.iter().map(|record| !record.outlived_its_migration()).collect();
        loop {
            let mut progressed = false;
            for index in 0..self.squashed.len() {
                if alive[index] {
                    continue;
                }
                let record = &self.squashed[index];
                let taken = taken_by
                    .iter()
                    .zip(&alive)
                    .any(|(taker, taker_alive)| *taker_alive && takes(taker, record, &tokens[index]));
                if taken || record.squashed_into.is_none() {
                    alive[index] = true;
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
        self.squashed
            .iter()
            .zip(alive)
            .filter(|(_, alive)| !alive)
            .map(|(record, _)| record.migration.as_str())
            .collect()
    }

    /// The original of `migration`, when it is a backport copy.
    pub fn original_of(&self, migration: &str) -> Option<&str> {
        self.copies.iter().find(|entry| entry.copy == migration).map(|entry| entry.original.as_str())
    }
}

/// A release to add to the settings file, with the changes that come with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRelease {
    /// The release, added after the last one, with the checksum of each of
    /// its migrations.
    pub release: ReleaseSettings,
    /// The new development parent, when it changes: a main-line release
    /// becomes it; a backport leaves it alone (`None`).
    pub development_parent: Option<String>,
    /// Backport links to add, e.g. from copies to their originals.
    pub satisfies: Vec<SatisfiesEntry>,
    /// Backport copies to record.
    pub copies: Vec<CopyEntry>,
    /// Declared dependencies of new migrations (merged or copied).
    pub dependencies: Vec<MigrationDependencies>,
    /// Migrations that no longer exist (merged away), whose declared
    /// dependencies are removed.
    pub removed_migrations: Vec<String>,
}

impl NewRelease {
    /// A main-line release cut on `current`: `release_name` with
    /// `checksums` (its migrations in run order) on top of the current
    /// development parent, which then moves onto it.
    pub fn cut(current: &Settings, release_name: &str, checksums: Vec<ChecksumEntry>) -> Self {
        NewRelease {
            release: ReleaseSettings {
                name: release_name.to_owned(),
                parent: current.development_parent.clone(),
                checksums,
            },
            development_parent: Some(release_name.to_owned()),
            satisfies: Vec::new(),
            copies: Vec::new(),
            dependencies: Vec::new(),
            removed_migrations: Vec::new(),
        }
    }

    /// `text` (a settings file) with this release added. Comments and
    /// formatting elsewhere are kept. Refuses a release name that exists or
    /// is not portable, an invalid checksum, a checksum already recorded,
    /// and dependencies already declared.
    pub fn add_to(&self, text: &str) -> Result<String, SettingsError> {
        let current = Settings::parse(text)?;
        self.check_addable(&current)?;
        let mut document = parse_document(text)?;
        self.add_release_table(&mut document);
        if let Some(parent) = &self.development_parent
            && let Some(development) = table_at(&mut document, "development")
        {
            development["parent"] = value(parent.as_str());
        }
        for migration in &self.removed_migrations {
            if let Some(table) = document.get_mut("dependencies").and_then(Item::as_table_mut) {
                table.remove(migration);
            }
        }
        let mut editor = SettingsEditor { document };
        for entry in &self.dependencies {
            editor.add_dependencies(entry);
        }
        let mut document = editor.document;
        for link in &self.satisfies {
            let Some(table) = table_at(&mut document, "satisfies") else { continue };
            let key = link.makes_unnecessary.as_str();
            let applied = link.applied_migration.as_str();
            let new_value = match table.get(key).and_then(Item::as_value) {
                None => Value::from(applied),
                Some(Value::String(existing)) => {
                    Value::Array([existing.value().as_str(), applied].into_iter().collect())
                }
                Some(Value::Array(existing)) => {
                    let mut list = existing.clone();
                    list.push(applied);
                    Value::Array(list)
                }
                Some(_) => Value::from(applied),
            };
            table[key] = Item::Value(new_value);
        }
        for entry in &self.copies {
            if let Some(copies) = table_at(&mut document, "copies") {
                copies[entry.copy.as_str()] = value(entry.original.as_str());
            }
        }
        Ok(document.to_string())
    }

    /// `[releases.<name>]` (and its checksums) after the last release.
    fn add_release_table(&self, document: &mut DocumentMut) {
        let last_position = document
            .get("releases")
            .and_then(Item::as_table)
            .map(highest_position)
            .unwrap_or_else(|| highest_position(document.as_table()));
        shift_positions_after(document.as_table_mut(), last_position);
        shift_positions_after(document.as_table_mut(), last_position + 1);
        let Some(releases) = table_at(document, "releases") else { return };
        releases.set_implicit(true);
        let mut table = Table::new();
        table.set_position(Some(last_position + 1));
        if let Some(parent) = &self.release.parent {
            table["parent"] = value(parent.as_str());
        }
        if !self.release.checksums.is_empty() {
            let mut checksums = Table::new();
            checksums.set_position(Some(last_position + 2));
            checksums.decor_mut().set_prefix("");
            for entry in &self.release.checksums {
                checksums[entry.migration.as_str()] = value(entry.checksum.as_str());
            }
            table["checksums"] = Item::Table(checksums);
        }
        table.decor_mut().set_prefix("\n");
        releases[self.release.name.as_str()] = Item::Table(table);
    }

    /// Everything [`NewRelease::add_to`] refuses, at once.
    fn check_addable(&self, current: &Settings) -> Result<(), SettingsError> {
        let mut problems = Problems::new();
        let name = &self.release.name;
        if let Some(problem) = release_name_problem(name) {
            problems.push(problem);
        }
        if let Some(existing) = current.releases.iter().find(|release| release.name.eq_ignore_ascii_case(name)) {
            problems.push(format!("release {} already exists", existing.name));
        }
        for entry in &self.release.checksums {
            if !is_valid_checksum(&entry.checksum) {
                problems.push(format!("the checksum of `{}` is not 64 lowercase hex digits", entry.migration));
            }
            if current.checksums().any(|recorded| recorded.migration == entry.migration) {
                problems.push(format!("a checksum of `{}` is already recorded", entry.migration));
            }
        }
        for entry in &self.dependencies {
            let removed = self.removed_migrations.contains(&entry.migration);
            if !removed && !current.dependencies_of(&entry.migration).is_empty() {
                problems.push(format!("dependencies of `{}` are already declared", entry.migration));
            }
        }
        problems.into_result((), |problems| SettingsError { problems })
    }
}

/// Changes to a settings file that keep its comments and formatting, checked
/// when finished.
#[derive(Debug)]
pub struct SettingsEditor {
    document: DocumentMut,
}

impl SettingsEditor {
    /// Start editing `text`, which must be a valid settings file.
    pub fn new(text: &str) -> Result<Self, SettingsError> {
        Settings::parse(text)?;
        Ok(SettingsEditor { document: parse_document(text)? })
    }

    /// Record what squashed migration `record.migration` replaced.
    pub fn add_squash_record(&mut self, record: &SquashRecord) {
        let mut entry = InlineTable::new();
        match &record.replaced {
            ReplacedMigrations::Hash(hash) => {
                entry.insert("hash", hash.as_str().into());
            }
            ReplacedMigrations::Migrations(migrations) => {
                let mut replaced = InlineTable::new();
                for migration in migrations {
                    replaced.insert(&migration.migration, migration.checksum.as_str().into());
                }
                entry.insert("replaced", Value::InlineTable(replaced));
                if let Some(squash) = &record.squash {
                    entry.insert("squash", squash.as_str().into());
                }
                if let Some(checksum) = &record.checksum {
                    entry.insert("checksum", checksum.as_str().into());
                }
            }
        }
        if let Some(squashed_into) = &record.squashed_into {
            entry.insert("squashed_into", squashed_into.as_str().into());
        }
        if record.in_development {
            entry.insert("development", true.into());
        }
        if let Some(squashed) = table_at(&mut self.document, "squashed") {
            squashed[record.migration.as_str()] = value(entry);
        }
    }

    /// Keep the record of what `migration` replaced when the squash with
    /// fingerprint `squashed_into` replaces `migration` too: a named record
    /// gets the migration's `checksum`; a `hash` record moves to the key
    /// `token` (the migration's token), so it does not name it. Nothing when
    /// `migration` has no record.
    pub fn keep_squash_record(&mut self, migration: &str, checksum: &str, token: &str, squashed_into: &str) {
        let Some(table) = self.document.get_mut("squashed").and_then(Item::as_table_mut) else { return };
        let Some(item) = table.get_mut(migration) else { return };
        if let Some(entry) = item.as_table_like_mut() {
            entry.insert("squashed_into", value(squashed_into));
            entry.insert("development", value(true));
        }
        let is_hash = item.as_table_like().is_some_and(|entry| entry.contains_key("hash"));
        if is_hash {
            if let Some(item) = table.remove(migration) {
                table.insert(token, item);
            }
        } else if let Some(entry) = item.as_table_like_mut() {
            entry.insert("checksum", value(checksum));
        }
    }

    /// Mark the record of `migration` as released: it no longer belongs to
    /// the development (see [`SquashRecord::in_development`]).
    pub fn release_squash_record(&mut self, migration: &str) {
        if let Some(entry) = self
            .document
            .get_mut("squashed")
            .and_then(Item::as_table_mut)
            .and_then(|table| table.get_mut(migration))
            .and_then(Item::as_table_like_mut)
        {
            entry.remove("development");
        }
    }

    /// Remove the record of what `migration` replaced.
    pub fn remove_squash_record(&mut self, migration: &str) {
        if let Some(table) = self.document.get_mut("squashed").and_then(Item::as_table_mut) {
            table.remove(migration);
        }
    }

    /// Declare the dependencies of `entry.migration`.
    pub fn add_dependencies(&mut self, entry: &MigrationDependencies) {
        let list: Array = entry
            .depends_on
            .iter()
            .map(|dependency| {
                let mut table = InlineTable::new();
                table.insert("on", dependency.migration.as_str().into());
                table.insert("reason", dependency.reason.as_str().into());
                Value::InlineTable(table)
            })
            .collect();
        if let Some(dependencies) = table_at(&mut self.document, "dependencies") {
            dependencies[entry.migration.as_str()] = value(list);
        }
    }

    /// Forget `migration` everywhere: its declared dependencies, copies,
    /// `satisfies` links (both ways), recorded checksum and squash record
    /// (unless [`SettingsEditor::keep_squash_record`] kept it).
    pub fn remove_migration(&mut self, migration: &str) {
        for key in ["dependencies", "copies"] {
            if let Some(table) = self.document.get_mut(key).and_then(Item::as_table_mut) {
                table.remove(migration);
            }
        }
        if let Some(table) = self.document.get_mut("squashed").and_then(Item::as_table_mut) {
            let kept =
                table.get(migration).and_then(Item::as_table_like).is_some_and(|entry| entry.contains_key("checksum"));
            if !kept {
                table.remove(migration);
            }
        }
        if let Some(table) = self.document.get_mut("copies").and_then(Item::as_table_mut) {
            table.retain(|_, item| item.as_str() != Some(migration));
        }
        if let Some(table) = self.document.get_mut("satisfies").and_then(Item::as_table_mut) {
            table.remove(migration);
            for (_, item) in table.iter_mut() {
                if let Some(Value::Array(list)) = item.as_value_mut() {
                    list.retain(|value| value.as_str() != Some(migration));
                }
            }
            table.retain(|_, item| match item.as_value() {
                Some(Value::String(applied)) => applied.value() != migration,
                Some(Value::Array(list)) => !list.is_empty(),
                _ => true,
            });
        }
        if let Some(releases) = self.document.get_mut("releases").and_then(Item::as_table_mut) {
            for (_, release) in releases.iter_mut() {
                if let Some(checksums) = release.get_mut("checksums").and_then(Item::as_table_like_mut) {
                    checksums.remove(migration);
                }
            }
        }
    }

    /// Remove release `name` (its parent, checksums, everything).
    pub fn remove_release(&mut self, name: &str) {
        if let Some(releases) = self.document.get_mut("releases").and_then(Item::as_table_mut) {
            releases.remove(name);
        }
    }

    /// Make release `name` the root (no parent).
    pub fn make_root(&mut self, name: &str) {
        if let Some(table) = self
            .document
            .get_mut("releases")
            .and_then(|releases| releases.get_mut(name))
            .and_then(Item::as_table_like_mut)
        {
            table.remove("parent");
        }
    }

    /// Record `checksums` for release `name` (added to what it records).
    pub fn add_checksums(&mut self, name: &str, checksums: &[ChecksumEntry]) {
        let Some(release) = self.document.get_mut("releases").and_then(|releases| releases.get_mut(name)) else {
            return;
        };
        if release.get("checksums").is_none() {
            let mut table = Table::new();
            table.decor_mut().set_prefix("");
            release["checksums"] = Item::Table(table);
        }
        if let Some(table) = release["checksums"].as_table_like_mut() {
            for entry in checksums {
                table.insert(&entry.migration, value(entry.checksum.as_str()));
            }
        }
    }

    /// The edited text, checked to be a valid settings file, without the
    /// squash records that now lead nowhere
    /// ([`Settings::stale_squash_records`]).
    pub fn finish(mut self) -> Result<String, SettingsError> {
        let text = self.document.to_string();
        let settings = Settings::parse(&text)?;
        let stale = settings.stale_squash_records();
        if stale.is_empty() {
            return Ok(text);
        }
        for migration in stale {
            self.remove_squash_record(migration);
        }
        let text = self.document.to_string();
        Settings::parse(&text)?;
        Ok(text)
    }
}

/// The table at `key` of the document, created when missing (or not a
/// table); `None` only if that failed.
fn table_at<'document>(document: &'document mut DocumentMut, key: &str) -> Option<&'document mut Table> {
    if document.get(key).is_none_or(|item| !item.is_table()) {
        let mut table = Table::new();
        table.set_implicit(key == "releases");
        document[key] = Item::Table(table);
    }
    document.get_mut(key).and_then(Item::as_table_mut)
}

/// The highest table position in `table` and below it (0 when none).
fn highest_position(table: &Table) -> isize {
    let own = table.position().unwrap_or(0);
    table.iter().filter_map(|(_, item)| item.as_table()).map(highest_position).fold(own, isize::max)
}

/// Make room for a table at `position + 1`, in `table` and every table below it.
fn shift_positions_after(table: &mut Table, position: isize) {
    if let Some(current) = table.position()
        && current > position
    {
        table.set_position(Some(current + 1));
    }
    for (_, item) in table.iter_mut() {
        match item {
            Item::Table(child) => shift_positions_after(child, position),
            Item::ArrayOfTables(children) => {
                children.iter_mut().for_each(|child| shift_positions_after(child, position))
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"# The example's settings.
naming = "sequence"

[releases.R1]
[releases.R1.checksums]
0001_a = "1111111111111111111111111111111111111111111111111111111111111111"

[releases."1.1.0"]
parent = "R1"
[releases."1.1.0".checksums]
0002_b = "2222222222222222222222222222222222222222222222222222222222222222"

# Unreleased work.
[development]
parent = "1.1.0"

[dependencies]
0003_c = [{ on = "0002_b", reason = "reads b" }]

[satisfies]
0005_fix = "0004_fix"
"#;

    fn checksum(digit: char) -> String {
        std::iter::repeat_n(digit, 64).collect()
    }

    #[test]
    fn parses_the_settings() {
        let settings = Settings::parse(EXAMPLE).unwrap();
        assert_eq!(settings.naming, NamingScheme::Sequence);
        assert_eq!((settings.released_directory.as_str(), settings.development_directory.as_str()), ("rel", "dev"));
        let names: Vec<&str> = settings.releases.iter().map(|release| release.name.as_str()).collect();
        assert_eq!(names, ["R1", "1.1.0"]);
        assert_eq!(settings.releases[1].parent.as_deref(), Some("R1"));
        assert_eq!(settings.releases[1].checksums[0].migration, "0002_b");
        assert_eq!(settings.development_parent.as_deref(), Some("1.1.0"));
        assert_eq!(settings.dependencies_of("0003_c")[0].reason, "reads b");
        assert_eq!(
            settings.satisfies,
            [SatisfiesEntry { applied_migration: "0004_fix".into(), makes_unnecessary: "0005_fix".into() }]
        );
    }

    #[test]
    fn folder_names_can_be_chosen() {
        for binary in ["--config=x", "a b", ""] {
            let problems =
                Settings::parse(&format!("migrations_binary = \"{binary}\"\n")).unwrap_err().problems.join("");
            assert!(problems.contains("must be the name of a binary"), "{binary}: {problems}");
        }
        let text = "released_folder = \"released\"\ndevelopment_folder = \"develop\"\n";
        let settings = Settings::parse(text).unwrap();
        assert_eq!(
            (settings.released_directory.as_str(), settings.development_directory.as_str()),
            ("released", "develop")
        );
        assert_eq!(settings.development_parent, None, "no release yet, so nothing to build on");
        let problems = Settings::parse("released_folder = \"dev\"\n").unwrap_err().problems.join("\n");
        assert!(problems.contains("must have different names"), "{problems}");
    }

    #[test]
    fn every_problem_is_reported() {
        let text = "colour = 1\nnaming = \"dates\"\nreleased_folder = \"a/b\"\n\
            [releases.development]\n[releases.CON]\nparent = 1\n[releases.R1]\n[releases.r1]\n\
            [releases.R1.checksums]\nx = \"no\"\n\
            [dependencies]\n0003_c = [{ on = \"0002_b\" }]\n";
        let problems = Settings::parse(text).unwrap_err().problems.join("\n");
        for expected in [
            "unknown key `colour`",
            "`naming` must be",
            "contains '/'",
            "reserved for the development migrations",
            "reserved device name",
            "`parent` must be a string",
            "differ only in case",
            "the checksum of `x` must be",
            "needs a non-empty `on` and `reason`",
            "[development] needs a `parent`",
        ] {
            assert!(problems.contains(expected), "{expected:?} not in:\n{problems}");
        }
    }

    #[test]
    fn release_names_are_free_form_but_portable() {
        for name in ["R4", "1.4.0", "2026.11", "2026.11.1", "winter-release", "v2 beta"] {
            assert_eq!(release_name_problem(name), None, "{name}");
        }
        for name in ["", ".", "..", "1.4.", "a/b", "a\\b", "a:b", "nul", "COM1", "lpt9.txt", "Development", " R1"] {
            assert!(release_name_problem(name).is_some(), "{name:?} should be refused");
        }
    }

    #[test]
    fn a_cut_adds_the_release_and_moves_development_keeping_comments() {
        let settings = Settings::parse(EXAMPLE).unwrap();
        let cut = NewRelease::cut(
            &settings,
            "R2",
            vec![ChecksumEntry { migration: "0003_c".into(), checksum: checksum('3') }],
        );
        let text = cut.add_to(EXAMPLE).unwrap();
        assert!(text.starts_with("# The example's settings.\n"), "{text}");
        assert!(text.contains("# Unreleased work.\n[development]"), "{text}");
        let after = Settings::parse(&text).unwrap();
        let names: Vec<&str> = after.releases.iter().map(|release| release.name.as_str()).collect();
        assert_eq!(names, ["R1", "1.1.0", "R2"]);
        assert_eq!(after.release("R2").unwrap().parent.as_deref(), Some("1.1.0"));
        assert_eq!(after.release("R2").unwrap().checksums, cut.release.checksums);
        assert_eq!(after.development_parent.as_deref(), Some("R2"));
        let r2 = text.find("[releases.R2]").unwrap();
        assert!(r2 < text.find("[development]").unwrap(), "the new release comes before [development]:\n{text}");
        assert!(text.find("[releases.\"1.1.0\".checksums]").unwrap() < r2, "{text}");
    }

    #[test]
    fn a_backport_records_copies_satisfies_and_dependencies() {
        let settings = Settings::parse(EXAMPLE).unwrap();
        let backport = NewRelease {
            release: ReleaseSettings {
                name: "R1p1".into(),
                parent: Some("R1".into()),
                checksums: vec![ChecksumEntry { migration: "0006_fix".into(), checksum: checksum('6') }],
            },
            development_parent: None,
            satisfies: vec![SatisfiesEntry {
                applied_migration: "0006_fix".into(),
                makes_unnecessary: "0005_fix".into(),
            }],
            copies: vec![CopyEntry { copy: "0006_fix".into(), original: "0004_fix".into() }],
            dependencies: vec![MigrationDependencies {
                migration: "0006_fix".into(),
                depends_on: vec![DeclaredDependency { migration: "0001_a".into(), reason: "changes a".into() }],
            }],
            removed_migrations: Vec::new(),
        };
        let after = Settings::parse(&backport.add_to(EXAMPLE).unwrap()).unwrap();
        assert_eq!(after.development_parent, settings.development_parent);
        assert_eq!(after.original_of("0006_fix"), Some("0004_fix"));
        assert_eq!(after.dependencies_of("0006_fix")[0].migration, "0001_a");
        let applied: Vec<&str> = after
            .satisfies
            .iter()
            .filter(|link| link.makes_unnecessary == "0005_fix")
            .map(|link| link.applied_migration.as_str())
            .collect();
        assert_eq!(applied, ["0004_fix", "0006_fix"]);
    }

    #[test]
    fn a_cut_refuses_what_cannot_be_added() {
        let settings = Settings::parse(EXAMPLE).unwrap();
        let mut cut = NewRelease::cut(
            &settings,
            "r1",
            vec![
                ChecksumEntry { migration: "0001_a".into(), checksum: checksum('1') },
                ChecksumEntry { migration: "0003_c".into(), checksum: "abc".into() },
            ],
        );
        cut.dependencies.push(MigrationDependencies { migration: "0003_c".into(), depends_on: Vec::new() });
        let problems = cut.add_to(EXAMPLE).unwrap_err().problems.join("\n");
        for expected in [
            "release R1 already exists",
            "a checksum of `0001_a` is already recorded",
            "the checksum of `0003_c` is not 64 lowercase hex digits",
            "dependencies of `0003_c` are already declared",
        ] {
            assert!(problems.contains(expected), "{expected:?} not in:\n{problems}");
        }
    }

    #[test]
    fn the_first_release_creates_the_tables() {
        let text = "naming = \"timestamp\"\n";
        let cut = NewRelease::cut(
            &Settings::parse(text).unwrap(),
            "1.0.0",
            vec![ChecksumEntry { migration: "20261129143005_a".into(), checksum: checksum('a') }],
        );
        let after = cut.add_to(text).unwrap();
        let settings = Settings::parse(&after).unwrap();
        assert_eq!(settings.releases[0].name, "1.0.0");
        assert_eq!(settings.releases[0].parent, None);
        assert_eq!(settings.development_parent.as_deref(), Some("1.0.0"));
    }

    #[test]
    fn squash_records_round_trip_and_migrations_can_be_forgotten() {
        let mut editor = SettingsEditor::new(EXAMPLE).unwrap();
        editor.add_squash_record(&SquashRecord {
            migration: "0006_squashed".into(),
            replaced: ReplacedMigrations::Migrations(vec![
                ChecksumEntry { migration: "0003_c".into(), checksum: checksum('3') },
                ChecksumEntry { migration: "0004_d".into(), checksum: checksum('4') },
            ]),
            squash: Some(checksum('5')),
            checksum: None,
            squashed_into: None,
            in_development: false,
        });
        editor.add_squash_record(&SquashRecord {
            migration: "0001_baseline".into(),
            replaced: ReplacedMigrations::Hash(checksum('b')),
            squash: None,
            checksum: None,
            squashed_into: None,
            in_development: false,
        });
        editor.remove_migration("0003_c");
        editor.remove_migration("0004_fix");
        let settings = Settings::parse(&editor.finish().unwrap()).unwrap();
        assert!(matches!(
            &settings.squash_record("0006_squashed").unwrap().replaced,
            ReplacedMigrations::Migrations(entries) if entries.len() == 2
        ));
        assert_eq!(settings.squash_record("0006_squashed").unwrap().squash, Some(checksum('5')));
        assert_eq!(settings.squash_record("0001_baseline").unwrap().replaced, ReplacedMigrations::Hash(checksum('b')));
        assert!(settings.dependencies_of("0003_c").is_empty(), "forgotten");
        assert!(settings.satisfies.is_empty(), "the link to a forgotten migration goes too");

        let mut editor = SettingsEditor::new(EXAMPLE).unwrap();
        editor.remove_migration("0001_a");
        editor.remove_release("R1");
        editor.make_root("1.1.0");
        editor.add_checksums("1.1.0", &[ChecksumEntry { migration: "0001_baseline".into(), checksum: checksum('9') }]);
        let settings = Settings::parse(&editor.finish().unwrap()).unwrap();
        assert_eq!(settings.releases.len(), 1);
        assert_eq!(settings.releases[0].parent, None);
        assert_eq!(settings.releases[0].checksums.len(), 2);

        let problems = Settings::parse("[squashed]\n0001_x = { hash = \"short\" }\n").unwrap_err().problems.join("");
        assert!(problems.contains("[squashed] `0001_x` must be"), "{problems}");
        // Squashed again: a named record keeps the migration's checksum, a
        // hash record moves to the migration's token; both stay.
        let mut editor = SettingsEditor::new(EXAMPLE).unwrap();
        for (migration, replaced) in [
            (
                "0006_named",
                ReplacedMigrations::Migrations(vec![ChecksumEntry {
                    migration: "0003_c".into(),
                    checksum: checksum('3'),
                }]),
            ),
            ("0007_hashed", ReplacedMigrations::Hash(checksum('7'))),
        ] {
            editor.add_squash_record(&SquashRecord {
                migration: migration.into(),
                replaced,
                squash: None,
                checksum: None,
                squashed_into: None,
                in_development: false,
            });
        }
        // The later squash (fingerprint `f`) that replaced both.
        let later = checksum('f');
        editor.keep_squash_record("0006_named", &checksum('6'), &checksum('a'), &later);
        editor.keep_squash_record("0007_hashed", &checksum('7'), &checksum('e'), &later);
        editor.remove_migration("0006_named");
        editor.remove_migration("0007_hashed");
        editor.add_squash_record(&SquashRecord {
            migration: "0008_later".into(),
            replaced: ReplacedMigrations::Hash(later.clone()),
            squash: None,
            checksum: None,
            squashed_into: None,
            in_development: false,
        });
        let text = editor.finish().unwrap();
        let settings = Settings::parse(&text).unwrap();
        let named = settings.squash_record("0006_named").unwrap();
        assert_eq!(named.checksum, Some(checksum('6')));
        assert_eq!(named.squashed_into, Some(later.clone()));
        assert!(named.outlived_its_migration());
        assert!(named.in_development, "until the next release cut");
        assert!(settings.squash_record("0007_hashed").is_none());
        let hashed = settings.squash_record(&checksum('e')).unwrap();
        assert_eq!(hashed.replaced, ReplacedMigrations::Hash(checksum('7')));
        assert_eq!(hashed.squashed_into, Some(later));
        assert!(hashed.outlived_its_migration());

        // The later squash's migration goes (retired, or squashed again with
        // nothing recorded): the records that led to it go with it.
        let mut editor = SettingsEditor::new(&text).unwrap();
        editor.remove_migration("0008_later");
        let settings = Settings::parse(&editor.finish().unwrap()).unwrap();
        assert!(settings.squashed.is_empty(), "{:?}", settings.squashed);
    }

    #[test]
    fn records_that_lead_nowhere_are_found_through_chains_of_squashes() {
        let hex = |digit: char| checksum(digit);
        let x = hex('0');
        // a -> b (named: lists a) -> t (hash `2`: b's squash) -> 0009_live (named: lists t);
        // d -> a squash `4` of which nothing is left; e has no `squashed_into`.
        // A squash `5` merged f's migration into a migration that is gone; its other
        // merged migration, 0011_m, is left but does not list f: f leads nowhere.
        // A hash squash `6` likewise: but its record that is left, 0012_n, turns
        // the whole set into each of its migrations, so g still leads to it.
        // h's migration is listed by 0013_o only in another version (checksum):
        // the replay matches id and checksum, so h leads nowhere.
        let text = format!(
            "[squashed]\n\
             0001_a = {{ replaced = {{ 0001_x = \"{x}\" }}, squash = \"{one}\", checksum = \"{x}\", squashed_into = \"{one_b}\" }}\n\
             0002_b = {{ replaced = {{ 0001_a = \"{x}\" }}, squash = \"{one_b}\", checksum = \"{x}\", squashed_into = \"{two}\" }}\n\
             {t} = {{ hash = \"{two}\", squashed_into = \"{three}\" }}\n\
             0009_live = {{ replaced = {{ 0003_t = \"{x}\" }}, squash = \"{three}\" }}\n\
             0004_d = {{ replaced = {{ 0004_y = \"{x}\" }}, checksum = \"{x}\", squashed_into = \"{four}\" }}\n\
             0005_e = {{ replaced = {{ 0005_z = \"{x}\" }}, checksum = \"{x}\" }}\n\
             0006_f = {{ replaced = {{ 0006_p = \"{x}\" }}, squash = \"{one}\", checksum = \"{x}\", squashed_into = \"{five}\" }}\n\
             0011_m = {{ replaced = {{ 0007_q = \"{x}\" }}, squash = \"{five}\" }}\n\
             {g} = {{ hash = \"{one}\", squashed_into = \"{six}\" }}\n\
             0012_n = {{ hash = \"{six}\" }}\n\
             0010_h = {{ replaced = {{ 0010_r = \"{x}\" }}, squash = \"{one}\", checksum = \"{x}\", squashed_into = \"{seven}\" }}\n\
             0013_o = {{ replaced = {{ 0010_h = \"{other}\" }}, squash = \"{seven}\" }}\n",
            one = hex('1'),
            one_b = hex('b'),
            two = hex('2'),
            three = hex('3'),
            four = hex('4'),
            five = hex('5'),
            six = hex('6'),
            seven = hex('7'),
            other = hex('8'),
            t = migration_token("0003_t", &x),
            g = migration_token("0008_g", &x),
        );
        let settings = Settings::parse(&text).unwrap();
        assert_eq!(settings.stale_squash_records(), vec!["0004_d", "0006_f", "0010_h"]);
        let settings = Settings::parse(&SettingsEditor::new(&text).unwrap().finish().unwrap()).unwrap();
        assert!(settings.squash_record("0004_d").is_none() && settings.squash_record("0006_f").is_none());
        assert_eq!(settings.squashed.len(), 9);

        let without_live = text.lines().filter(|line| !line.starts_with("0009_live")).collect::<Vec<_>>().join("\n");
        let settings = Settings::parse(&without_live).unwrap();
        let mut stale = settings.stale_squash_records();
        stale.sort_unstable();
        let t = migration_token("0003_t", &x);
        assert_eq!(stale, vec!["0001_a", "0002_b", "0004_d", "0006_f", "0010_h", t.as_str()], "the whole chain");
    }
}
