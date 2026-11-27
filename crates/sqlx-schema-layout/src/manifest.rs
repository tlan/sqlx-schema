//! `migration.toml`: optional facts about one migration that its SQL does
//! not show, kept in the migration's own directory so they move with it.
//!
//! ```toml
//! # Migrations this one needs beyond what the SQL analysis finds, e.g.
//! # because its Rust code reads data another migration writes.
//! [[depends_on]]
//! migration = "dev_0003_backfill_names"
//! reason = "the code reads person.display_name, which dev_0003 fills"
//! ```
//!
//! A backport copy written by `release propose` also names its original:
//!
//! ```toml
//! copy_of = "dev_0007_display_names"
//! ```
//!
//! A copy without a `MigrationDefinition` of its own runs with its
//! original's (execution mode, Rust code).

use std::fmt;
use std::path::Path;

use toml_edit::{DocumentMut, Item, Table};

use crate::problems::Problems;

/// A dependency declared by hand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclaredDependency {
    /// The migration that must run first.
    pub migration: String,
    /// Why: kept for reviewers, and shown when a release selection pulls the
    /// dependency in.
    pub reason: String,
}

/// The parsed contents of a `migration.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MigrationManifest {
    /// Migrations this one needs, beyond what the SQL analysis finds.
    pub depends_on: Vec<DeclaredDependency>,
    /// The migration this one is a backport copy of.
    pub copy_of: Option<String>,
}

/// A `migration.toml` could not be read or has the wrong shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationManifestError {
    /// What is wrong, one entry per problem.
    pub problems: Vec<String>,
}

impl fmt::Display for MigrationManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", crate::MIGRATION_FILE, self.problems.join("; "))
    }
}

impl std::error::Error for MigrationManifestError {}

impl MigrationManifest {
    /// Parse the contents of a `migration.toml`.
    pub fn parse(text: &str) -> Result<Self, MigrationManifestError> {
        let file = crate::MIGRATION_FILE;
        let document = text
            .parse::<DocumentMut>()
            .map_err(|error| MigrationManifestError { problems: vec![format!("{file} is not valid TOML: {error}")] })?;
        let mut problems = Problems::new();
        for (key, _) in document.iter() {
            if key != "depends_on" && key != "copy_of" {
                problems.push(format!("{file}: unknown key `{key}`"));
            }
        }
        let copy_of = match document.get("copy_of").map(Item::as_str) {
            None => None,
            Some(Some(original)) if !original.trim().is_empty() => Some(original.to_owned()),
            Some(_) => {
                problems.push(format!("{file}: `copy_of` must be a migration id"));
                None
            }
        };
        let mut depends_on = Vec::new();
        match document.get("depends_on").map(Item::as_array_of_tables) {
            None => {}
            Some(None) => problems.push(format!("{file}: `depends_on` must be written as [[depends_on]] tables")),
            Some(Some(tables)) => {
                for (index, table) in tables.iter().enumerate() {
                    let context = format!("{file}: [[depends_on]] number {}", index + 1);
                    for (key, _) in table.iter() {
                        if key != "migration" && key != "reason" {
                            problems.push(format!("{context}: unknown key `{key}`"));
                        }
                    }
                    match (required_text(table, "migration"), required_text(table, "reason")) {
                        (Ok(migration), Ok(reason)) => depends_on.push(DeclaredDependency { migration, reason }),
                        (migration, reason) => {
                            problems.extend_in(&context, migration.err().into_iter().chain(reason.err()));
                        }
                    }
                }
            }
        }
        problems.into_result(MigrationManifest { depends_on, copy_of }, |problems| MigrationManifestError { problems })
    }

    /// The file's text; `parse` reads it back unchanged.
    pub fn to_toml(&self) -> String {
        let mut document = DocumentMut::new();
        if let Some(original) = &self.copy_of {
            document["copy_of"] = toml_edit::value(original.as_str());
        }
        let mut tables = toml_edit::ArrayOfTables::new();
        for dependency in &self.depends_on {
            let mut table = toml_edit::Table::new();
            table["migration"] = toml_edit::value(dependency.migration.as_str());
            table["reason"] = toml_edit::value(dependency.reason.as_str());
            tables.push(table);
        }
        if !tables.is_empty() {
            document["depends_on"] = Item::ArrayOfTables(tables);
        }
        document.to_string()
    }

    /// Read and parse `path`.
    pub fn read(path: &Path) -> Result<Self, MigrationManifestError> {
        let text = std::fs::read_to_string(path).map_err(|error| MigrationManifestError {
            problems: vec![format!("cannot read {}: {error}", crate::MIGRATION_FILE)],
        })?;
        Self::parse(&text)
    }
}

/// The non-empty text at `key` of a `[[depends_on]]` table, or what is wrong
/// with it.
fn required_text(table: &Table, key: &str) -> Result<String, String> {
    match table.get(key).map(Item::as_str) {
        Some(Some(text)) if !text.trim().is_empty() => Ok(text.to_owned()),
        Some(Some(_)) => Err(format!("`{key}` is empty")),
        Some(None) => Err(format!("`{key}` must be a string")),
        None => Err(format!("`{key}` is missing")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_declared_dependencies() {
        let manifest =
            MigrationManifest::parse("[[depends_on]]\nmigration = \"dev_0003\"\nreason = \"code reads it\"\n").unwrap();
        assert_eq!(
            manifest.depends_on,
            [DeclaredDependency { migration: "dev_0003".into(), reason: "code reads it".into() }]
        );
        assert_eq!(MigrationManifest::parse("").unwrap(), MigrationManifest::default());
        assert_eq!(MigrationManifest::parse(&manifest.to_toml()).unwrap(), manifest);
        let copy = MigrationManifest { copy_of: Some("dev_0007".into()), ..manifest };
        assert_eq!(MigrationManifest::parse(&copy.to_toml()).unwrap(), copy);
    }

    #[test]
    fn requires_a_reason_and_rejects_unknown_keys() {
        let error = MigrationManifest::parse("colour = 1\n[[depends_on]]\nmigration = \"dev_0003\"\nreason = \" \"\n")
            .unwrap_err();
        let problems = error.problems.join("\n");
        assert!(problems.contains("unknown key `colour`") && problems.contains("`reason` is empty"), "{problems}");
    }
}
