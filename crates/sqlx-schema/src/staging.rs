//! Directories that appear complete or not at all.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Error, FileContext};

/// A directory built under a hidden temporary name next to its final place
/// and renamed into place by [`StagedDirectory::finish`]. Dropped unfinished
/// (an error halfway), the temporary directory is removed, so a failed
/// `propose` leaves nothing that blocks a retry or confuses `reject`.
pub(crate) struct StagedDirectory {
    temporary: PathBuf,
    target: PathBuf,
    finished: bool,
}

impl StagedDirectory {
    /// Start building `target`, which must not exist yet.
    pub(crate) fn new(target: &Path) -> Result<Self, Error> {
        let parent = target.parent().unwrap_or(Path::new("."));
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let temporary = parent.join(format!(".{name}.partial"));
        // Left by a process that was killed while building it.
        if temporary.exists() {
            fs::remove_dir_all(&temporary).at(&temporary)?;
        }
        fs::create_dir_all(&temporary).at(&temporary)?;
        Ok(StagedDirectory { temporary, target: target.to_owned(), finished: false })
    }

    /// Write `text` to `relative_path` inside the directory.
    pub(crate) fn write(&self, relative_path: &str, text: &str) -> Result<(), Error> {
        let path = self.temporary.join(relative_path);
        fs::write(&path, text).at(&path)
    }

    /// Where to write the contents.
    pub(crate) fn path(&self) -> &Path {
        &self.temporary
    }

    /// Move the complete directory into place.
    pub(crate) fn finish(mut self) -> Result<(), Error> {
        fs::rename(&self.temporary, &self.target).at(&self.target)?;
        self.finished = true;
        Ok(())
    }
}

impl Drop for StagedDirectory {
    fn drop(&mut self) {
        if !self.finished {
            let _ = fs::remove_dir_all(&self.temporary);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appears_only_when_finished() {
        let root = std::env::temp_dir().join(format!("sqlx_schema_staging_{}", std::process::id()));
        let target = root.join("R4");
        {
            let staged = StagedDirectory::new(&target).unwrap();
            fs::write(staged.path().join("a.sql"), "x").unwrap();
            assert!(!target.exists());
            // Dropped without finish: as if an error happened halfway.
        }
        assert!(!target.exists() && !root.join(".R4.partial").exists());

        let staged = StagedDirectory::new(&target).unwrap();
        fs::write(staged.path().join("a.sql"), "x").unwrap();
        staged.finish().unwrap();
        assert!(target.join("a.sql").is_file());
        let _ = fs::remove_dir_all(&root);
    }
}
