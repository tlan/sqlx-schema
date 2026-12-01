//! Writing a new development migration from SQL (an adopted database's
//! baseline, a generated migration), all or nothing.

use std::time::SystemTime;

use sqlx_schema_layout::{MigrationsLayout, Settings};

use crate::catalog::MigrationCatalog;
use crate::error::Error;
use crate::file_changes::FileChanges;
use crate::schema::DatabaseSchema;

/// `schema` limited to the schemas the settings file's `[schema] schemas`
/// names (all of it when it names none): what the migration set manages.
pub(crate) fn in_scope(layout: &MigrationsLayout, schema: &DatabaseSchema) -> Result<DatabaseSchema, Error> {
    let schemas = scope(layout)?;
    Ok(if schemas.is_empty() { schema.clone() } else { schema.restricted_to(&schemas) })
}

/// The settings file's `[schema] schemas` (empty: all of them).
pub(crate) fn scope(layout: &MigrationsLayout) -> Result<Vec<String>, Error> {
    let settings = Settings::read(&layout.settings_path()).map_err(|error| Error::refused(error.to_string()))?;
    Ok(settings.schema.schemas)
}

/// The SQL of a new development migration.
pub(crate) struct SqlMigration<'text> {
    /// What it does, e.g. `baseline` (lowercase letters, digits and `_`).
    pub(crate) description: &'text str,
    /// `up.pre.sql`, `up.pre.2.sql`, ...: files that commit one after
    /// another, so each may use what the one before committed.
    pub(crate) up: &'text [String],
    /// `down.pre.sql`, ...; none when it cannot be undone.
    pub(crate) down: &'text [String],
}

/// Write `migration` as the next development migration of the set in
/// `layout`, after checking the set on disk is the one `catalog` was built
/// from. Returns its id and the files written (relative to the crate).
pub(crate) fn write(
    catalog: &MigrationCatalog,
    layout: &MigrationsLayout,
    migration: &SqlMigration<'_>,
) -> Result<(String, Vec<String>), Error> {
    let description = migration.description;
    let valid = !description.is_empty()
        && description
            .chars()
            .all(|character| character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_');
    if !valid {
        return Err(Error::refused(format!(
            "the description `{description}` may only contain lowercase letters, digits and `_`"
        )));
    }
    let tree = catalog.tree();
    crate::source_check::ensure_source_matches(catalog, layout, tree.release(tree.development()).migrations.clone())?;
    let settings_path = layout.settings_path();
    let settings = Settings::read(&settings_path).map_err(|error| Error::refused(error.to_string()))?;
    let existing: Vec<&str> = catalog.migrations().iter().map(|migration| migration.id.as_str()).collect();
    let Some(id) = settings.naming.new_ids(existing, &[description], SystemTime::now()).into_iter().next() else {
        return Err(Error::refused("no id could be chosen for the new migration"));
    };
    let directory = layout.development_path().join(&id);
    if directory.exists() {
        return Err(Error::refused(format!("{} already exists", layout.relative(&directory))));
    }
    let mut files: Vec<(std::path::PathBuf, &str)> = Vec::new();
    for (direction, texts) in [("up", migration.up), ("down", migration.down)] {
        for (index, text) in texts.iter().enumerate() {
            let name =
                if index == 0 { format!("{direction}.pre.sql") } else { format!("{direction}.pre.{}.sql", index + 1) };
            files.push((directory.join(name), text.as_str()));
        }
    }
    FileChanges::apply_all_or_nothing(
        &format!("writing migration {id}"),
        |changes| {
            for (path, text) in &files {
                changes.create_file(path, text)?;
            }
            Ok(())
        },
        || {
            let _ = std::fs::remove_dir(&directory);
        },
    )?;
    Ok((id, files.iter().map(|(path, _)| layout.relative(path)).collect()))
}
