//! Command line for the example migrations: `example-migrations --help`.

use std::process::ExitCode;
use std::sync::Arc;

use sqlx_schema_example::ExampleVerificationHooks;

#[tokio::main]
async fn main() -> ExitCode {
    sqlx_schema::cli::run_command_line(sqlx_schema_example::catalog(), Arc::new(ExampleVerificationHooks)).await
}
