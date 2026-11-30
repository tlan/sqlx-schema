//! Where migrations' Rust code lives: `src/migrations/m<id>.rs` (or a code
//! folder `src/migrations/m<id>/mod.rs`), declared in the module file
//! `src/migrations/mod.rs` or `src/migrations.rs`.
//!
//! The `catalog!` macro, `new --code`, squash and retirement all find code
//! files and the module file here, so they agree on what a crate holds.

use std::fs;
use std::path::{Path, PathBuf};

/// The code folder of a crate and the files in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeDirectory {
    /// `<crate>/src/migrations`.
    pub directory: PathBuf,
}

impl CodeDirectory {
    /// The code folder of the crate in `crate_directory`.
    pub fn in_crate(crate_directory: &Path) -> Self {
        CodeDirectory { directory: crate_directory.join("src").join("migrations") }
    }

    /// The module file that declares the code modules: `src/migrations/mod.rs`
    /// or `src/migrations.rs`, whichever exists (`mod.rs` when both do, which
    /// the compiler refuses anyway); `src/migrations/mod.rs` when neither does,
    /// the file to create.
    pub fn module_file(&self) -> PathBuf {
        let inside = self.directory.join("mod.rs");
        let beside = self.directory.with_extension("rs");
        if !inside.is_file() && beside.is_file() { beside } else { inside }
    }

    /// The code of migration `id` as a file or folder: `m<id>.rs` or the
    /// folder `m<id>/` (with its `mod.rs`), when it exists.
    pub fn code_of(&self, id: &str) -> Option<PathBuf> {
        let file = self.directory.join(format!("m{id}.rs"));
        let folder = self.directory.join(format!("m{id}"));
        if file.is_file() {
            Some(file)
        } else if folder.join("mod.rs").is_file() {
            Some(folder)
        } else {
            None
        }
    }

    /// The files whose text the checksum covers for the code at `path` (a
    /// file, or a code folder), with the header each gets: none for a single
    /// file; for a folder every `.rs` file in it, in path order, each headed
    /// by `// file: <path in the folder>` with `/` separators.
    pub fn checksummed_files(path: &Path) -> Vec<(Option<String>, PathBuf)> {
        if !path.is_dir() {
            return vec![(None, path.to_path_buf())];
        }
        let mut files = rust_files(path);
        files.sort();
        files
            .into_iter()
            .map(|file| {
                let relative = file.strip_prefix(path).unwrap_or(&file).components();
                let relative: Vec<String> =
                    relative.map(|component| component.as_os_str().to_string_lossy().into_owned()).collect();
                (Some(format!("// file: {}\n", relative.join("/"))), file)
            })
            .collect()
    }

    /// The text the checksum covers for the code of migration `id` on disk
    /// (what `catalog!` embeds as `MigrationDefinition::code_source`), or
    /// `None` when it has no code file.
    ///
    /// # Errors
    /// A code file that cannot be read.
    pub fn code_source(&self, id: &str) -> Result<Option<String>, (PathBuf, std::io::Error)> {
        let Some(path) = self.code_of(id) else { return Ok(None) };
        let mut text = String::new();
        for (header, file) in Self::checksummed_files(&path) {
            text.push_str(header.as_deref().unwrap_or(""));
            text.push_str(&fs::read_to_string(&file).map_err(|error| (file.clone(), error))?);
        }
        Ok(Some(text))
    }
}

/// Every `.rs` file in `folder` and its subfolders, in no particular order.
fn rust_files(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(folder) else { return Vec::new() };
    entries
        .flatten()
        .map(|entry| entry.path())
        .flat_map(|path| {
            if path.is_dir() {
                rust_files(&path)
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                vec![path]
            } else {
                Vec::new()
            }
        })
        .collect()
}

/// The module `line` declares (`mod x;`, `pub mod x;`, `pub(crate) mod x {`),
/// if it declares one.
pub fn declared_module(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let rest = line.strip_prefix("pub ").or_else(|| line.strip_prefix("pub(crate) ")).unwrap_or(line);
    let name = rest.strip_prefix("mod ")?.trim().trim_end_matches(['{', ';']).trim();
    (!name.is_empty() && name.chars().all(|character| character.is_alphanumeric() || character == '_')).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_declarations_are_found() {
        assert_eq!(declared_module("pub mod m0004_split_name;"), Some("m0004_split_name"));
        assert_eq!(declared_module("  mod m0004_split_name ;"), Some("m0004_split_name"));
        assert_eq!(declared_module("pub(crate) mod helpers {"), Some("helpers"));
        assert_eq!(declared_module("// pub mod m0004_split_name;"), None);
        assert_eq!(declared_module("use m0004_split_name;"), None);
    }

    #[test]
    fn the_module_file_is_mod_rs_or_the_file_beside_the_folder() {
        let crate_directory = std::env::temp_dir().join(format!("sqlx_schema_code_{}", std::process::id()));
        let _ = fs::remove_dir_all(&crate_directory);
        let code = CodeDirectory::in_crate(&crate_directory);
        assert_eq!(code.module_file(), crate_directory.join("src").join("migrations").join("mod.rs"));
        fs::create_dir_all(&code.directory).unwrap();
        fs::write(crate_directory.join("src").join("migrations.rs"), "pub mod m0001_a;\n").unwrap();
        assert_eq!(code.module_file(), crate_directory.join("src").join("migrations.rs"));

        assert_eq!(code.code_source("0001_a").unwrap(), None);
        fs::write(code.directory.join("m0001_a.rs"), "// a\n").unwrap();
        assert_eq!(code.code_source("0001_a").unwrap().as_deref(), Some("// a\n"));
        let folder = code.directory.join("m0002_b");
        fs::create_dir_all(folder.join("steps")).unwrap();
        fs::write(folder.join("mod.rs"), "// b\n").unwrap();
        fs::write(folder.join("steps").join("one.rs"), "// one\n").unwrap();
        assert_eq!(
            code.code_source("0002_b").unwrap().as_deref(),
            Some("// file: mod.rs\n// b\n// file: steps/one.rs\n// one\n")
        );
        fs::remove_dir_all(&crate_directory).unwrap();
    }
}
