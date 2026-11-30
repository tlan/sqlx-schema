//! Reading the TOML files of proposals (squash and selection), collecting
//! every problem instead of stopping at the first.

use std::fs;
use std::path::{Path, PathBuf};

use sqlx_schema_layout::toml_edit::{DocumentMut, Item, Table, Value};
use sqlx_schema_layout::{DeclaredDependency, MigrationsLayout, Problems};

use crate::error::{Error, FileContext};
use crate::migration::MigrationChecksum;

/// The two kinds of proposal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProposalKind {
    /// `squash propose`: [`crate::squash::SQUASH_FILE`].
    Squash,
    /// `release propose`: [`crate::selection::SELECTION_FILE`].
    Release,
}

impl ProposalKind {
    fn file_name(self) -> &'static str {
        match self {
            ProposalKind::Squash => crate::squash::SQUASH_FILE,
            ProposalKind::Release => crate::selection::SELECTION_FILE,
        }
    }

    fn label(self) -> &'static str {
        match self {
            ProposalKind::Squash => "squash",
            ProposalKind::Release => "release",
        }
    }
}

/// Where a proposal lives, `<migrations>/proposals/<release>/`, and its
/// description file.
pub(crate) struct ProposalLocation {
    proposals_directory: PathBuf,
    release_name: String,
    kind: ProposalKind,
}

impl ProposalLocation {
    /// The proposal of `kind` for `release_name`, refusing names that are not
    /// safe as a directory name (see [`check_release_name`]).
    pub(crate) fn new(layout: &MigrationsLayout, release_name: &str, kind: ProposalKind) -> Result<Self, Error> {
        check_release_name(release_name)?;
        Ok(Self::validated(layout, release_name, kind))
    }

    /// Like [`ProposalLocation::new`], for a name already checked (a
    /// proposal that was read or created).
    pub(crate) fn validated(layout: &MigrationsLayout, release_name: &str, kind: ProposalKind) -> Self {
        ProposalLocation { proposals_directory: layout.proposals_path(), release_name: release_name.to_owned(), kind }
    }

    /// `<migrations>/proposals/<release>/`.
    pub(crate) fn directory(&self) -> PathBuf {
        self.proposals_directory.join(&self.release_name)
    }

    /// The description file.
    pub(crate) fn file_path(&self) -> PathBuf {
        self.directory().join(self.kind.file_name())
    }

    /// The description file's text.
    pub(crate) fn read(&self) -> Result<String, Error> {
        let path = self.file_path();
        fs::read_to_string(&path).map_err(|error| {
            Error::refused(format!(
                "no {} proposal for {}: cannot read {}: {error}",
                self.kind.label(),
                self.release_name,
                path.display()
            ))
        })
    }

    /// Refuse a description file recorded for another release (on a
    /// case-insensitive filesystem `r3p1` finds R3p1's directory).
    pub(crate) fn check_recorded_release(&self, recorded: &str) -> Result<(), Error> {
        if recorded == self.release_name.as_str() {
            Ok(())
        } else {
            Err(Error::refused(format!(
                "{} is for release {recorded}, not {}",
                self.file_path().display(),
                self.release_name
            )))
        }
    }

    /// The error for a description file with `problems`; it names the file.
    pub(crate) fn invalid(&self, problems: Problems) -> Error {
        Error::refused(format!("{} is invalid: {}", self.file_path().display(), problems.join("; ")))
    }

    /// Replace the description file's text.
    pub(crate) fn write(&self, text: &str) -> Result<(), Error> {
        let path = self.file_path();
        fs::write(&path, text).at(&path)
    }

    /// Delete the proposal (reject).
    pub(crate) fn delete(&self) -> Result<(), Error> {
        let directory = self.directory();
        fs::remove_dir_all(&directory).at(&directory)?;
        self.remove_proposals_directory_if_empty();
        Ok(())
    }

    /// Delete the proposal after it was accepted: cleanup, so a failure is
    /// only reported (what to delete by hand), never an error.
    pub(crate) fn delete_after_accept(&self) -> Option<String> {
        let directory = self.directory();
        let leftover = fs::remove_dir_all(&directory)
            .err()
            .map(|error| format!("could not delete {}: {error}; delete it by hand", directory.display()));
        self.remove_proposals_directory_if_empty();
        leftover
    }

    fn remove_proposals_directory_if_empty(&self) {
        // Fails harmlessly when other proposals remain.
        let _ = fs::remove_dir(&self.proposals_directory);
    }
}

/// Whether a migration read from disk now (`loaded`) differs from the one
/// that was verified, compared under the definition it was verified with
/// (a backport copy runs with its original's). `None`: not verified at all.
pub(crate) fn changed_since_verified(
    loaded: &sqlx_schema_layout::LoadedMigration,
    verified: Option<&crate::migration::Migration>,
    release: crate::release::ReleaseName,
) -> bool {
    let now = crate::leak::loaded_migration(loaded, release);
    verified.is_none_or(|then| then.checksum != MigrationChecksum::of(now.files, &then.definition))
}

/// Write migration files (`(file name, text)`) into `directory`, which is created.
pub(crate) fn write_files<'file>(
    directory: &Path,
    files: impl IntoIterator<Item = (&'file str, &'file str)>,
) -> Result<(), Error> {
    fs::create_dir_all(directory).at(directory)?;
    for (name, text) in files {
        let path = directory.join(name);
        fs::write(&path, text).at(&path)?;
    }
    Ok(())
}

/// Reads the values of a proposal file, collecting what is wrong.
#[derive(Default)]
pub(crate) struct ProposalReader {
    pub(crate) problems: Problems,
}

impl ProposalReader {
    /// The string at `key` of `table`; empty (and a problem) when missing.
    pub(crate) fn string(&mut self, table: &Table, key: &str, place: &str) -> String {
        match table.get(key).and_then(Item::as_str) {
            Some(text) => text.to_owned(),
            None => {
                self.problems.push(format!("{place}: `{key}` must be a string"));
                String::new()
            }
        }
    }

    /// The array of strings in `item`; empty (and a problem) when it is not one.
    pub(crate) fn strings(&mut self, item: &Item, key: &str, place: &str) -> Vec<String> {
        let strings = item.as_array().and_then(|array| {
            array.iter().map(|element| element.as_str().map(str::to_owned)).collect::<Option<Vec<String>>>()
        });
        strings.unwrap_or_else(|| {
            self.problems.push(format!("{place}: `{key}` must be an array of strings"));
            Vec::new()
        })
    }

    /// The array of strings at `key` of `table`; empty (and a problem) when
    /// missing or not one.
    pub(crate) fn strings_at(&mut self, table: &Table, key: &str, place: &str) -> Vec<String> {
        match table.get(key) {
            Some(item) => self.strings(item, key, place),
            None => {
                self.problems.push(format!("{place}: `{key}` must be an array of strings"));
                Vec::new()
            }
        }
    }

    /// The declared dependencies in `item`, a list of `{ on, reason }`.
    pub(crate) fn dependencies(&mut self, item: &Item, place: &str) -> Vec<DeclaredDependency> {
        let entries: Option<Vec<DeclaredDependency>> = item.as_array().and_then(|array| {
            array
                .iter()
                .map(|entry| {
                    let table = entry.as_inline_table()?;
                    let text = |key: &str| table.get(key).and_then(Value::as_str).map(str::to_owned);
                    Some(DeclaredDependency { migration: text("on")?, reason: text("reason")? })
                })
                .collect()
        });
        entries.unwrap_or_else(|| {
            self.problems.push(format!("{place}: `depends_on` must be a list of {{ on = \"...\", reason = \"...\" }}"));
            Vec::new()
        })
    }

    /// The `[[key]]` tables of `document`; none when absent.
    pub(crate) fn tables(&mut self, document: &DocumentMut, key: &str) -> Vec<Table> {
        match document.get(key) {
            None => Vec::new(),
            Some(item) => match item.as_array_of_tables() {
                Some(tables) => tables.iter().cloned().collect(),
                None => {
                    self.problems.push(format!("`{key}` must be written as [[{key}]] tables"));
                    Vec::new()
                }
            },
        }
    }
}

/// Refuse a release name that is not a portable folder name (see
/// [`sqlx_schema_layout::release_name_problem`]): release names become
/// folder names, so a migrations folder stays usable on every system.
pub(crate) fn check_release_name(release_name: &str) -> Result<(), Error> {
    match sqlx_schema_layout::release_name_problem(release_name) {
        Some(problem) => Err(Error::refused(problem)),
        None => Ok(()),
    }
}
