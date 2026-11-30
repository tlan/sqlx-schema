//! Showing connection options without their password.

use std::fmt;

use sqlx::postgres::PgConnectOptions;

/// `Debug` and `Display` for connection options that leave out the password
/// (sqlx's own `Debug` includes it): `user@host:port/database`.
pub(crate) struct Redacted<'options>(pub(crate) &'options PgConnectOptions);

impl fmt::Display for Redacted<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let options = self.0;
        write!(
            formatter,
            "{}@{}:{}/{}",
            options.get_username(),
            options.get_host(),
            options.get_port(),
            options.get_database().unwrap_or("")
        )
    }
}

impl fmt::Debug for Redacted<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "\"{self}\"")
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;
    use crate::verify::ScratchServerSource;

    #[test]
    fn debug_output_never_contains_the_password() {
        let options = PgConnectOptions::from_str("postgres://admin:hunter2@db.example:5433/postgres").unwrap();
        assert_eq!(Redacted(&options).to_string(), "admin@db.example:5433/postgres");
        let source = ScratchServerSource::Existing { administration: Box::new(options) };
        let debug = format!("{source:?}");
        assert!(debug.contains("admin@db.example:5433/postgres") && !debug.contains("hunter2"), "{debug}");
    }

    #[test]
    fn runner_debug_output_never_contains_the_password() {
        let options = PgConnectOptions::from_str("postgres://admin:hunter2@db.example/app").unwrap();
        let catalog = std::sync::Arc::new(crate::plan::tests::scenario_catalog());
        let builder = crate::Runner::builder(catalog, options);
        let builder_debug = format!("{builder:?}");
        let runner_debug = format!("{:?}", builder.build().unwrap());
        for debug in [builder_debug, runner_debug] {
            assert!(debug.contains("admin@db.example:5432/app") && !debug.contains("hunter2"), "{debug}");
        }
    }
}
