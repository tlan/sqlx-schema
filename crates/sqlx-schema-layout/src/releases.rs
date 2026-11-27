//! `releases.toml`: the release tree and the `satisfies` links.
//!
//! ```toml
//! # Releases in the order they were released.
//! [[release]]
//! name = "R1"
//! migrations = ["r1_0001_create_person"]
//!
//! [[release]]
//! name = "R1p1"
//! parent = "R1"
//! migrations = ["r1p1_0001_add_email"]
//!
//! # Unreleased work on top of the main head.
//! [development]
//! parent = "R1p1"
//! migrations = ["dev_0001_add_phone"]
//!
//! # A backported fix and its forward-port: once the first ran, the second never runs.
//! [[satisfies]]
//! applied_migration = "r1p3_0001_lowercase_email"
//! makes_unnecessary = "r2p1_0001_lowercase_email"
//! ```
//!
//! The file is only read and checked for shape here; the release tree itself
//! (parents, missing migrations, ...) is validated when `sqlx-schema` builds
//! its catalog.

use std::fmt;
use std::path::Path;

use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, value};

use crate::problems::Problems;

/// A shipped release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseEntry {
    /// Unique name, e.g. `R2p1`.
    pub name: String,
    /// The release it builds on; `None` only for the root.
    pub parent: Option<String>,
    /// Migrations it adds, in the order they run.
    pub migrations: Vec<String>,
}

/// The unreleased work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevelopmentEntry {
    /// The release it builds on (the main head).
    pub parent: String,
    /// Unreleased migrations, in the order they run.
    pub migrations: Vec<String>,
}

/// Once `applied_migration` ran, `makes_unnecessary` never runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SatisfiesEntry {
    /// The migration whose being applied makes the other unnecessary.
    pub applied_migration: String,
    /// The migration every upgrade then skips.
    pub makes_unnecessary: String,
}

/// The parsed contents of `releases.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleasesFile {
    /// Shipped releases in the order they were released.
    pub releases: Vec<ReleaseEntry>,
    /// The unreleased work.
    pub development: DevelopmentEntry,
    /// Backport links.
    pub satisfies: Vec<SatisfiesEntry>,
}

/// `releases.toml` could not be read or has the wrong shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleasesFileError {
    /// What is wrong, one entry per problem.
    pub problems: Vec<String>,
}

impl fmt::Display for ReleasesFileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(formatter, "{} has problems:", crate::RELEASES_FILE)?;
        for problem in &self.problems {
            writeln!(formatter, "  - {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ReleasesFileError {}

impl ReleasesFileError {
    fn one(problem: impl Into<String>) -> Self {
        ReleasesFileError { problems: vec![problem.into()] }
    }
}

/// Collects problems while reading the document.
struct Reader {
    problems: Problems,
}

impl Reader {
    fn string(&mut self, table: &Table, key: &str, context: &str) -> Option<String> {
        match table.get(key) {
            None => {
                self.problems.push(format!("{context}: `{key}` is missing"));
                None
            }
            Some(item) => match item.as_str() {
                Some(text) => Some(text.to_owned()),
                None => {
                    self.problems.push(format!("{context}: `{key}` must be a string"));
                    None
                }
            },
        }
    }

    fn optional_string(&mut self, table: &Table, key: &str, context: &str) -> Option<String> {
        table.get(key).and_then(|_| self.string(table, key, context))
    }

    fn strings(&mut self, table: &Table, key: &str, context: &str) -> Vec<String> {
        let Some(item) = table.get(key) else {
            self.problems.push(format!("{context}: `{key}` is missing (use [] for none)"));
            return Vec::new();
        };
        let Some(array) = item.as_array() else {
            self.problems.push(format!("{context}: `{key}` must be an array of strings"));
            return Vec::new();
        };
        let mut strings = Vec::new();
        for element in array {
            match element.as_str() {
                Some(text) => strings.push(text.to_owned()),
                None => self.problems.push(format!("{context}: `{key}` must contain only strings")),
            }
        }
        strings
    }

    fn unknown_keys(&mut self, table: &Table, known: &[&str], context: &str) {
        for (key, _) in table.iter() {
            if !known.contains(&key) {
                self.problems.push(format!("{context}: unknown key `{key}`"));
            }
        }
    }
}

fn parse_document(text: &str) -> Result<DocumentMut, ReleasesFileError> {
    text.parse::<DocumentMut>().map_err(|error| ReleasesFileError::one(format!("not valid TOML: {error}")))
}

impl ReleasesFile {
    /// Parse the contents of `releases.toml`.
    pub fn parse(text: &str) -> Result<Self, ReleasesFileError> {
        let document = parse_document(text)?;
        let mut reader = Reader { problems: Problems::new() };
        for (key, _) in document.iter() {
            if !["release", "development", "satisfies"].contains(&key) {
                reader.problems.push(format!("unknown top-level key `{key}`"));
            }
        }

        let mut releases = Vec::new();
        match document.get("release").map(Item::as_array_of_tables) {
            None => reader.problems.push("no [[release]] entries; there must be at least a root release".to_owned()),
            Some(None) => reader.problems.push("`release` must be written as [[release]] tables".to_owned()),
            Some(Some(tables)) => {
                for (index, table) in tables.iter().enumerate() {
                    let context = format!("[[release]] number {}", index + 1);
                    reader.unknown_keys(table, &["name", "parent", "migrations"], &context);
                    let name = reader.string(table, "name", &context);
                    let context = name.as_ref().map_or(context, |name| format!("release {name}"));
                    let parent = reader.optional_string(table, "parent", &context);
                    let migrations = reader.strings(table, "migrations", &context);
                    if let Some(name) = name {
                        releases.push(ReleaseEntry { name, parent, migrations });
                    }
                }
            }
        }

        let development = match document.get("development").map(Item::as_table) {
            None => {
                reader.problems.push("[development] is missing".to_owned());
                None
            }
            Some(None) => {
                reader.problems.push("`development` must be a [development] table".to_owned());
                None
            }
            Some(Some(table)) => {
                let context = "[development]";
                reader.unknown_keys(table, &["parent", "migrations"], context);
                let parent = reader.string(table, "parent", context);
                let migrations = reader.strings(table, "migrations", context);
                parent.map(|parent| DevelopmentEntry { parent, migrations })
            }
        };

        let mut satisfies = Vec::new();
        match document.get("satisfies").map(Item::as_array_of_tables) {
            None => {}
            Some(None) => reader.problems.push("`satisfies` must be written as [[satisfies]] tables".to_owned()),
            Some(Some(tables)) => {
                for (index, table) in tables.iter().enumerate() {
                    let context = format!("[[satisfies]] number {}", index + 1);
                    reader.unknown_keys(table, &["applied_migration", "makes_unnecessary"], &context);
                    let applied = reader.string(table, "applied_migration", &context);
                    let unnecessary = reader.string(table, "makes_unnecessary", &context);
                    if let (Some(applied_migration), Some(makes_unnecessary)) = (applied, unnecessary) {
                        satisfies.push(SatisfiesEntry { applied_migration, makes_unnecessary });
                    }
                }
            }
        }

        match development {
            Some(development) if reader.problems.is_empty() => Ok(ReleasesFile { releases, development, satisfies }),
            _ => Err(ReleasesFileError { problems: reader.problems.into_vec() }),
        }
    }

    /// Read and parse `path`.
    pub fn read(path: &Path) -> Result<Self, ReleasesFileError> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| ReleasesFileError::one(format!("cannot read {}: {error}", path.display())))?;
        Self::parse(&text)
    }
}

/// `text` (a `releases.toml`) after a release cut: a new `[[release]]`
/// named `release_name` with `migrations`, whose parent is the current
/// development parent, and `[development]` moved on top of it with no
/// migrations. Comments and formatting elsewhere are kept.
pub fn cut_release(text: &str, release_name: &str, migrations: &[String]) -> Result<String, ReleasesFileError> {
    let current = ReleasesFile::parse(text)?;
    NewRelease::cut(&current, release_name, migrations.to_vec()).add_to(text)
}

/// A release to add to `releases.toml`, with the changes that come with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRelease {
    /// The release, added after the last one.
    pub release: ReleaseEntry,
    /// The new `[development]`, when it changes: a main-line release takes
    /// migrations out of development and becomes its parent; a backport
    /// leaves it alone (`None`).
    pub development: Option<DevelopmentEntry>,
    /// `[[satisfies]]` links to append, e.g. from backport copies to their originals.
    pub satisfies: Vec<SatisfiesEntry>,
}

impl NewRelease {
    /// A release cut on `current`: `release_name` with `migrations` on top of
    /// the current development parent, and development moved onto it with
    /// no migrations.
    pub fn cut(current: &ReleasesFile, release_name: &str, migrations: Vec<String>) -> Self {
        NewRelease {
            release: ReleaseEntry {
                name: release_name.to_owned(),
                parent: Some(current.development.parent.clone()),
                migrations,
            },
            development: Some(DevelopmentEntry { parent: release_name.to_owned(), migrations: Vec::new() }),
            satisfies: Vec::new(),
        }
    }

    /// `text` (a `releases.toml`) with this release added. Comments and
    /// formatting elsewhere are kept. Refuses a release name that exists.
    pub fn add_to(&self, text: &str) -> Result<String, ReleasesFileError> {
        let NewRelease { release, development, satisfies } = self;
        let development = development.as_ref();
        let current = ReleasesFile::parse(text)?;
        if current.releases.iter().any(|existing| existing.name == release.name) {
            return Err(ReleasesFileError::one(format!("release {} already exists", release.name)));
        }
        let mut document = parse_document(text)?;

        let mut table = Table::new();
        table["name"] = value(release.name.as_str());
        if let Some(parent) = &release.parent {
            table["parent"] = value(parent.as_str());
        }
        table["migrations"] = value(release.migrations.iter().map(String::as_str).collect::<Array>());
        // Directly after the last release, before [development].
        let last_position = document["release"]
            .as_array_of_tables()
            .and_then(|tables| tables.iter().filter_map(Table::position).max())
            .unwrap_or(0);
        table.set_position(Some(last_position + 1));
        shift_positions_after(&mut document, last_position);
        match document["release"].as_array_of_tables_mut() {
            Some(tables) => tables.push(table),
            None => {
                let mut tables = ArrayOfTables::new();
                tables.push(table);
                document["release"] = Item::ArrayOfTables(tables);
            }
        }

        if let Some(new_development) = development {
            let table = document["development"].as_table_mut().expect("parse checked [development]");
            table["parent"] = value(new_development.parent.as_str());
            table["migrations"] = value(new_development.migrations.iter().map(String::as_str).collect::<Array>());
        }

        if !satisfies.is_empty() {
            if document.get("satisfies").is_none() {
                document["satisfies"] = Item::ArrayOfTables(ArrayOfTables::new());
            }
            let tables = document["satisfies"].as_array_of_tables_mut().expect("parse checked [[satisfies]]");
            for link in satisfies {
                let mut table = Table::new();
                table["applied_migration"] = value(link.applied_migration.as_str());
                table["makes_unnecessary"] = value(link.makes_unnecessary.as_str());
                tables.push(table);
            }
        }
        Ok(document.to_string())
    }
}

/// Make room for a table at `position + 1`.
fn shift_positions_after(document: &mut DocumentMut, position: isize) {
    let shift = |table: &mut Table| {
        if let Some(current) = table.position()
            && current > position
        {
            table.set_position(Some(current + 1));
        }
    };
    for (_, item) in document.iter_mut() {
        match item {
            Item::Table(table) => shift(table),
            Item::ArrayOfTables(tables) => tables.iter_mut().for_each(shift),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"# The release tree.
[[release]]
name = "R1"
migrations = ["r1_a"]

[[release]]
name = "R2"
parent = "R1" # the next major release
migrations = ["r2_a", "r2_b"]

# Unreleased work.
[development]
parent = "R2"
migrations = ["dev_a", "dev_b"]

[[satisfies]]
applied_migration = "r1p1_fix"
makes_unnecessary = "r2p1_fix"
"#;

    #[test]
    fn parses_releases_development_and_satisfies() {
        let file = ReleasesFile::parse(EXAMPLE).unwrap();
        assert_eq!(file.releases.len(), 2);
        assert_eq!(file.releases[1].parent.as_deref(), Some("R1"));
        assert_eq!(
            file.development,
            DevelopmentEntry { parent: "R2".into(), migrations: vec!["dev_a".into(), "dev_b".into()] }
        );
        assert_eq!(file.satisfies[0].makes_unnecessary, "r2p1_fix");
    }

    #[test]
    fn reports_every_problem() {
        let error = ReleasesFile::parse(
            "[[release]]\nparent = 1\nmigrations = \"r1\"\ncolour = \"red\"\n[development]\nmigrations = []\n",
        )
        .unwrap_err();
        let problems = error.problems.join("\n");
        for expected in ["unknown key `colour`", "`name` is missing", "must be an array", "`parent` is missing"] {
            assert!(problems.contains(expected), "{expected} not in:\n{problems}");
        }
    }

    #[test]
    fn cut_release_appends_after_the_last_release_and_keeps_comments() {
        let cut = cut_release(EXAMPLE, "R3", &["r3_0001_squashed".to_owned()]).unwrap();
        let file = ReleasesFile::parse(&cut).unwrap();
        let names: Vec<&str> = file.releases.iter().map(|release| release.name.as_str()).collect();
        assert_eq!(names, ["R1", "R2", "R3"]);
        assert_eq!(file.releases[2].parent.as_deref(), Some("R2"));
        assert_eq!(file.releases[2].migrations, ["r3_0001_squashed"]);
        assert_eq!(file.development, DevelopmentEntry { parent: "R3".into(), migrations: Vec::new() });
        assert_eq!(file.satisfies.len(), 1);
        assert!(cut.contains("# The release tree.") && cut.contains("# the next major release"), "{cut}");
        assert!(cut.find("name = \"R3\"").unwrap() < cut.find("[development]").unwrap(), "{cut}");
    }

    #[test]
    fn add_release_for_a_main_line_patch_and_a_backport() {
        let patch = ReleaseEntry { name: "R2p1".into(), parent: Some("R2".into()), migrations: vec!["dev_b".into()] };
        let remaining = DevelopmentEntry { parent: "R2p1".into(), migrations: vec!["dev_a".into()] };
        let text = NewRelease { release: patch.clone(), development: Some(remaining.clone()), satisfies: Vec::new() }
            .add_to(EXAMPLE)
            .unwrap();
        let file = ReleasesFile::parse(&text).unwrap();
        assert_eq!(file.releases[2], patch);
        assert_eq!(file.development, remaining);

        let backport =
            ReleaseEntry { name: "R1p1".into(), parent: Some("R1".into()), migrations: vec!["r1p1_0001_dev_b".into()] };
        let link = SatisfiesEntry { applied_migration: "r1p1_0001_dev_b".into(), makes_unnecessary: "dev_b".into() };
        let text = NewRelease { release: backport.clone(), development: None, satisfies: vec![link.clone()] }
            .add_to(&text)
            .unwrap();
        let file = ReleasesFile::parse(&text).unwrap();
        assert_eq!(file.releases[3], backport);
        assert_eq!(file.development, remaining, "a backport leaves development alone");
        assert_eq!(file.satisfies[1], link);
        assert!(text.find("name = \"R1p1\"").unwrap() < text.find("[development]").unwrap(), "{text}");
    }

    #[test]
    fn cut_release_refuses_an_existing_name() {
        assert!(cut_release(EXAMPLE, "R2", &[]).is_err());
    }
}
