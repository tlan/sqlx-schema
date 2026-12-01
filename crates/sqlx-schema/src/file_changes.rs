//! A small undo log for commands that change the migrations directory, so
//! that a failure halfway leaves it as it was.
//!
//! Every change is a rename (directories move into place, or out of the way
//! into a proposal directory instead of being deleted) or a file replaced
//! through a temporary file and a rename. On failure, [`FileChanges::roll_back`]
//! undoes them in reverse order; deleting what was moved out of the way is
//! left to the caller once everything succeeded.

use std::fs;

use sqlx_schema_layout::Problems;

use crate::error::{Error, FileContext};
use std::io;
use std::path::{Path, PathBuf};

/// The changes made so far, in order.
#[derive(Debug, Default)]
pub(crate) struct FileChanges {
    done: Vec<Change>,
}

#[derive(Debug)]
enum Change {
    Renamed { from: PathBuf, to: PathBuf },
    Replaced { path: PathBuf, old_text: String },
    Created { path: PathBuf },
}

impl FileChanges {
    /// Make the changes `work` makes, all or nothing: when it fails, undo
    /// what it did, run `clean_up` (removing its helpers), and say whether
    /// everything was undone. `description` names the command, e.g.
    /// `accepting the squash proposal for R4`.
    pub(crate) fn apply_all_or_nothing(
        description: &str,
        work: impl FnOnce(&mut FileChanges) -> Result<(), Error>,
        clean_up: impl FnOnce(),
    ) -> Result<(), Error> {
        let mut changes = FileChanges::default();
        let Err(error) = work(&mut changes) else { return Ok(()) };
        let not_undone = changes.roll_back().err().unwrap_or_default();
        clean_up();
        Err(Error::ChangesFailed { description: description.to_owned(), source: Box::new(error), not_undone })
    }

    /// Rename `from` to `to` (both on the same filesystem).
    pub(crate) fn rename(&mut self, from: &Path, to: &Path) -> Result<(), Error> {
        let moving = |error: io::Error| io::Error::new(error.kind(), format!("moving it to {}: {error}", to.display()));
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).at(parent)?;
        }
        fs::rename(from, to).map_err(moving).at(from)?;
        self.done.push(Change::Renamed { from: from.to_owned(), to: to.to_owned() });
        Ok(())
    }

    /// Replace the text of `path`, writing `temporary` first and renaming it
    /// over `path`, so `path` is never half-written.
    pub(crate) fn replace_file(&mut self, path: &Path, new_text: &str, temporary: &Path) -> Result<(), Error> {
        let old_text = fs::read_to_string(path).at(path)?;
        fs::write(temporary, new_text).at(temporary)?;
        fs::rename(temporary, path).at(path)?;
        self.done.push(Change::Replaced { path: path.to_owned(), old_text });
        Ok(())
    }

    /// Write a new file `path` (refusing to overwrite one); undone by
    /// deleting it.
    pub(crate) fn create_file(&mut self, path: &Path, text: &str) -> Result<(), Error> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).at(parent)?;
        }
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(path).at(path)?;
        self.done.push(Change::Created { path: path.to_owned() });
        io::Write::write_all(&mut file, text.as_bytes()).at(path)?;
        Ok(())
    }

    /// Undo every change, newest first. Returns what could not be undone.
    pub(crate) fn roll_back(self) -> Result<(), Problems> {
        let mut failures = Problems::new();
        for change in self.done.into_iter().rev() {
            let result = match &change {
                Change::Renamed { from, to } => fs::rename(to, from),
                Change::Replaced { path, old_text } => fs::write(path, old_text),
                Change::Created { path } => fs::remove_file(path),
            };
            if let Err(error) = result {
                failures.push(match change {
                    Change::Renamed { from, to } => {
                        format!("move {} back to {}: {error}", to.display(), from.display())
                    }
                    Change::Replaced { path, .. } => format!("restore {}: {error}", path.display()),
                    Change::Created { path } => format!("delete {}: {error}", path.display()),
                });
            }
        }
        failures.into_result((), |failures| failures)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roll_back_restores_renames_and_files() {
        let root = std::env::temp_dir().join(format!("sqlx_schema_file_changes_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a/file.sql"), "SELECT 1;").unwrap();
        fs::write(root.join("sqlx-schema.toml"), "old").unwrap();

        let mut changes = FileChanges::default();
        changes.rename(&root.join("a"), &root.join("moved/a")).unwrap();
        changes.replace_file(&root.join("sqlx-schema.toml"), "new", &root.join("sqlx-schema.toml.new")).unwrap();
        assert_eq!(fs::read_to_string(root.join("sqlx-schema.toml")).unwrap(), "new");
        assert!(changes.rename(&root.join("missing"), &root.join("b")).is_err(), "a failed change is not recorded");

        changes.roll_back().unwrap();
        assert_eq!(fs::read_to_string(root.join("a/file.sql")).unwrap(), "SELECT 1;");
        assert_eq!(fs::read_to_string(root.join("sqlx-schema.toml")).unwrap(), "old");
        assert!(!root.join("moved/a").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_failure_halfway_is_undone_and_names_the_file() {
        let root = std::env::temp_dir().join(format!("sqlx_schema_all_or_nothing_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("a")).unwrap();
        let mut cleaned_up = false;
        let error = FileChanges::apply_all_or_nothing(
            "accepting the test proposal",
            |changes| {
                changes.rename(&root.join("a"), &root.join("b"))?;
                changes.rename(&root.join("missing"), &root.join("c"))
            },
            || cleaned_up = true,
        )
        .unwrap_err();
        assert!(cleaned_up && root.join("a").exists() && !root.join("b").exists());
        let message = error.to_string();
        assert!(message.starts_with("accepting the test proposal failed ("), "{message}");
        assert!(message.contains(&root.join("missing").display().to_string()), "{message}");
        assert!(message.ends_with("; nothing was changed"), "{message}");
        assert!(matches!(&error, Error::ChangesFailed { source, .. } if matches!(**source, Error::File { .. })));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn what_could_not_be_undone_is_listed() {
        let error = Error::ChangesFailed {
            description: "accepting X".to_owned(),
            source: Box::new(Error::refused("disk full")),
            not_undone: Problems::one("move b back to a: denied"),
        };
        assert_eq!(
            error.to_string(),
            "accepting X failed (disk full); it could not be undone completely; fix by hand: move b back to a: denied"
        );
    }
}
