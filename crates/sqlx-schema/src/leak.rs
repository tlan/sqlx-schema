//! Turning text read at run time (proposal files) into catalog types, which
//! refer to `'static` embedded files: the text is leaked. Fine for the
//! one-shot squash and release commands, which build a handful of these;
//! see the memory note in [`crate::squash`] and [`crate::selection`].

use sqlx_schema_layout::{LoadedDirectionFiles, LoadedMigration, LoadedSqlFile};

use crate::migration::{DirectionFiles, EmbeddedMigration, Migration, MigrationDefinition, SqlFile};
use crate::release::ReleaseName;

/// Turn migration files read at run time into a [`Migration`] with
/// default settings (single transaction, no code).
///
pub(crate) fn loaded_migration(loaded: &LoadedMigration, release: ReleaseName) -> Migration {
    let leak_file = |file: &LoadedSqlFile| SqlFile { file_name: text(&file.file_name), sql: text(&file.sql) };
    let leak_direction = |files: &LoadedDirectionFiles| DirectionFiles {
        pre: Box::leak(files.pre.iter().map(leak_file).collect::<Vec<_>>().into_boxed_slice()),
        post: Box::leak(files.post.iter().map(leak_file).collect::<Vec<_>>().into_boxed_slice()),
        abort: files.abort.as_ref().map(leak_file),
    };
    let id = text(&loaded.migration_id);
    let embedded: &'static EmbeddedMigration = Box::leak(Box::new(EmbeddedMigration {
        id,
        up: leak_direction(&loaded.up),
        down: leak_direction(&loaded.down),
        depends_on: declared_dependencies(&loaded.depends_on),
        copy_of: loaded.copy_of.as_deref().map(text),
    }));
    Migration::new(embedded, MigrationDefinition::defaults(id), release)
}

/// The declared dependencies of a loaded migration, leaked like its files.
pub(crate) fn declared_dependencies(
    declared: &[sqlx_schema_layout::DeclaredDependency],
) -> &'static [crate::migration::DeclaredDependency] {
    let leaked: Vec<crate::migration::DeclaredDependency> = declared
        .iter()
        .map(|dependency| crate::migration::DeclaredDependency {
            migration: text(&dependency.migration),
            reason: text(&dependency.reason),
        })
        .collect();
    Box::leak(leaked.into_boxed_slice())
}

/// `text` as `'static`.
pub(crate) fn text(text: &str) -> &'static str {
    Box::leak(text.to_owned().into_boxed_str())
}

/// A list of strings, leaked like [`text`].
pub(crate) fn texts(items: &[String]) -> &'static [&'static str] {
    Box::leak(items.iter().map(|item| text(item)).collect::<Vec<_>>().into_boxed_slice())
}
