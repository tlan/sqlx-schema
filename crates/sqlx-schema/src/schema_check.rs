//! Checking a database's schema against its release's expected schema
//! (`schema.json` or `schema.yaml`, written when the release was cut), so
//! changes made outside the migrations show before an upgrade builds on
//! them, and an upgrade's result can be confirmed. No scratch server is
//! needed: the expected schema is part of the build.

use std::fmt;

use sqlx::PgConnection;

use crate::catalog::MigrationCatalog;
use crate::error::Error;
use crate::plan::ReleaseMatch;
use crate::release::ReleaseName;
use crate::schema::{DatabaseSchema, SchemaComparison};

/// What happens when a database's schema differs from its release's
/// expected schema ([`RunnerOptions`](crate::RunnerOptions)).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SchemaCheck {
    /// Nothing is compared (the default).
    #[default]
    NotChecked,
    /// The differences become a [`Warning`](crate::Warning), and so does a
    /// check that could not run (no expected schema to compare with).
    Warn,
    /// The command fails with [`Error::SchemaDrift`]; a check that could
    /// not run is a warning.
    Refuse,
}

/// When the schema was checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SchemaCheckMoment {
    /// Before migrations ran: changes made outside them.
    BeforeUpgrade,
    /// After an upgrade: the target release's schema.
    AfterUpgrade,
    /// On request ([`Runner::verify_schema`](crate::Runner::verify_schema)) or at startup.
    Now,
}

impl fmt::Display for SchemaCheckMoment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            SchemaCheckMoment::BeforeUpgrade => "before the upgrade",
            SchemaCheckMoment::AfterUpgrade => "after the upgrade",
            SchemaCheckMoment::Now => "now",
        })
    }
}

/// The result of comparing a database's schema with its release's expected
/// schema.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SchemaVerification {
    /// The release compared with, when there was one.
    pub release: Option<ReleaseName>,
    /// The comparison (expected first, the database second); `None` when
    /// nothing was compared.
    pub comparison: Option<SchemaComparison>,
    /// Why nothing was compared.
    pub not_checked: Option<String>,
    /// The expected schema was written on another PostgreSQL major version,
    /// which can print definitions differently.
    pub version_note: Option<String>,
}

impl SchemaVerification {
    pub(crate) fn not_checked(release: Option<ReleaseName>, reason: impl Into<String>) -> Self {
        SchemaVerification { release, comparison: None, not_checked: Some(reason.into()), version_note: None }
    }

    /// Whether the schemas were compared and differ.
    pub fn has_differences(&self) -> bool {
        self.comparison.as_ref().is_some_and(|comparison| !comparison.is_identical())
    }
}

impl fmt::Display for SchemaVerification {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let release = self.release.map_or_else(|| "its release".to_owned(), |release| release.to_string());
        match (&self.comparison, &self.not_checked) {
            (_, Some(reason)) => write!(formatter, "schema not checked: {reason}")?,
            (Some(comparison), None) if comparison.is_identical() => {
                write!(formatter, "the schema matches {release}'s expected schema")?;
                for warning in &comparison.column_order_warnings {
                    write!(formatter, "\nwarning: {}", crate::error::printable(warning))?;
                }
            }
            (Some(comparison), None) => write!(
                formatter,
                "the schema differs from {release}'s expected schema (expected first, the database second): {}",
                comparison.summary(10)
            )?,
            (None, None) => write!(formatter, "schema not checked")?,
        }
        if let Some(note) = &self.version_note {
            write!(formatter, "\nnote: {note}")?;
        }
        Ok(())
    }
}

/// Compare the database `connection` is connected to with the expected
/// schema of the release `release_match` names.
pub(crate) async fn verify_schema_on(
    catalog: &MigrationCatalog,
    connection: &mut PgConnection,
    release_match: &ReleaseMatch,
) -> Result<SchemaVerification, Error> {
    let release = match release_match {
        ReleaseMatch::Exactly(release) => *release,
        ReleaseMatch::Empty => return Ok(SchemaVerification::not_checked(None, "no migrations have run")),
        ReleaseMatch::Between { .. } => {
            return Ok(SchemaVerification::not_checked(None, "the database is between releases"));
        }
        ReleaseMatch::HasUnknownMigrations(_) => {
            return Ok(SchemaVerification::not_checked(None, "the database ran migrations this build does not know"));
        }
    };
    verify_against_release(catalog, connection, release).await
}

/// Compare the database with `release`'s expected schema.
pub(crate) async fn verify_against_release(
    catalog: &MigrationCatalog,
    connection: &mut PgConnection,
    release: ReleaseName,
) -> Result<SchemaVerification, Error> {
    let Some(file) = catalog.tree().release(release).expected_schema else {
        let reason = if catalog.tree().release(release).kind == crate::ReleaseKind::Development {
            "development has no expected schema (a release gets one when it is cut)".to_owned()
        } else {
            format!("{release} has no expected schema (it was cut before sqlx-schema 0.3)")
        };
        return Ok(SchemaVerification::not_checked(Some(release), reason));
    };
    let expected = file
        .read()
        .map_err(|error| Error::Verification(format!("the expected schema of {release} cannot be read: {error}")))?;
    let live = DatabaseSchema::capture(connection).await?;
    let live = if expected.scope.is_empty() { live } else { live.restricted_to(&expected.scope) };
    let version_note = (expected.server_major_version != live.server_major_version).then(|| {
        format!(
            "{release}'s expected schema was written on PostgreSQL {} and the database runs {}; \
             definitions can be printed differently",
            expected.server_major_version, live.server_major_version
        )
    });
    Ok(SchemaVerification {
        release: Some(release),
        comparison: Some(expected.compare(&live)),
        not_checked: None,
        version_note,
    })
}
