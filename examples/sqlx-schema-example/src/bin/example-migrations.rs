//! The example project's development and operations command line:
//! `example-migrations --help`.

use std::process::ExitCode;
use std::sync::Arc;

use sqlx_schema::cli::MigrationCli;
use sqlx_schema_example::ExampleVerificationHooks;

#[tokio::main]
async fn main() -> ExitCode {
    let catalog = match sqlx_schema_example::catalog() {
        Ok(catalog) => catalog,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    MigrationCli::new(catalog).development_commands(Arc::new(ExampleVerificationHooks)).run().await
}
