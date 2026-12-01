//! Schema files: JSON and YAML (the model as it is) and SQL (rendered).

use std::fmt;
use std::path::Path;

use super::{DatabaseSchema, SCHEMA_FILE_FORMAT_VERSION};

/// How a schema is written to a file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SchemaFormat {
    /// The model as JSON (the default for a release's expected schema).
    #[default]
    Json,
    /// The model as YAML.
    Yaml,
    /// `CREATE` statements ([`DatabaseSchema::render_sql`]). Reads well in
    /// review, but reading it back means building it on a database:
    /// interpreting DDL without PostgreSQL would be guessing.
    Sql,
}

impl SchemaFormat {
    /// `json`, `yaml` (or `yml`) or `sql`, in any case.
    pub fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "json" => Some(SchemaFormat::Json),
            "yaml" | "yml" => Some(SchemaFormat::Yaml),
            "sql" => Some(SchemaFormat::Sql),
            _ => None,
        }
    }

    /// The format a file's extension names.
    pub fn of_path(path: &Path) -> Option<Self> {
        path.extension().and_then(|extension| extension.to_str()).and_then(SchemaFormat::parse)
    }

    /// The usual file extension.
    pub fn extension(self) -> &'static str {
        match self {
            SchemaFormat::Json => "json",
            SchemaFormat::Yaml => "yaml",
            SchemaFormat::Sql => "sql",
        }
    }
}

impl fmt::Display for SchemaFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.extension())
    }
}

/// A schema file could not be written or read.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SchemaFileError {
    /// Not valid JSON or YAML, or not a schema.
    #[error("not a valid {format} schema file: {message}")]
    Invalid {
        /// The format it was read as.
        format: SchemaFormat,
        /// What is wrong.
        message: String,
    },
    /// Written by a newer version of sqlx-schema.
    #[error(
        "the schema file has format {found}; this version of sqlx-schema reads format {SCHEMA_FILE_FORMAT_VERSION}"
    )]
    NewerFormat {
        /// The file's format version.
        found: u32,
    },
    /// SQL cannot be read back without a database.
    #[error("an SQL schema cannot be read without a database; build it on a scratch database and capture that")]
    SqlNeedsDatabase,
    /// The schema cannot be written as SQL.
    #[error(transparent)]
    NotRenderable(#[from] super::DependencyCycle),
}

impl DatabaseSchema {
    /// The schema as text in `format`; SQL is [`DatabaseSchema::render_sql`]
    /// (objects it cannot render are listed in a comment at the top).
    pub fn to_text(&self, format: SchemaFormat) -> Result<String, SchemaFileError> {
        let invalid = |message: String| SchemaFileError::Invalid { format, message };
        match format {
            SchemaFormat::Json => serde_json::to_string_pretty(self)
                .map(|mut text| {
                    text.push('\n');
                    text
                })
                .map_err(|error| invalid(error.to_string())),
            SchemaFormat::Yaml => serde_norway::to_string(self).map_err(|error| invalid(error.to_string())),
            SchemaFormat::Sql => {
                let rendered = self.render_sql()?;
                let mut text = String::new();
                if !rendered.not_rendered.is_empty() {
                    text.push_str("-- Not rendered (the schema model cannot describe them):\n");
                    for object in &rendered.not_rendered {
                        text.push_str(&format!("--   {}\n", crate::error::printable(object).replace('\n', " ")));
                    }
                    text.push('\n');
                }
                text.push_str(&rendered.sql);
                Ok(text)
            }
        }
    }

    /// Read a schema written by [`DatabaseSchema::to_text`] as JSON or YAML.
    pub fn from_text(format: SchemaFormat, text: &str) -> Result<Self, SchemaFileError> {
        let invalid = |message: String| SchemaFileError::Invalid { format, message };
        let schema: DatabaseSchema = match format {
            SchemaFormat::Json => serde_json::from_str(text).map_err(|error| invalid(error.to_string()))?,
            SchemaFormat::Yaml => serde_norway::from_str(text).map_err(|error| invalid(error.to_string()))?,
            SchemaFormat::Sql => return Err(SchemaFileError::SqlNeedsDatabase),
        };
        if schema.format > SCHEMA_FILE_FORMAT_VERSION {
            return Err(SchemaFileError::NewerFormat { found: schema.format });
        }
        Ok(schema)
    }
}
