//! The application server: it never migrates, it only refuses to start on a
//! database that is not at the release it was built for.

use std::process::ExitCode;
use std::str::FromStr;

use sqlx_schema::sqlx::postgres::PgConnectOptions;
use sqlx_schema::{Runner, StartupPolicy};

async fn check_database() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("EXAMPLE_DATABASE_URL").map_err(|_| "set EXAMPLE_DATABASE_URL")?;
    let runner = Runner::builder(sqlx_schema_example::catalog()?, PgConnectOptions::from_str(&url)?).build()?;
    for warning in runner.ensure_ready(StartupPolicy::Require).await?.warnings {
        eprintln!("warning: {warning}");
    }
    println!("database at {}; serving", runner.target_release());
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    match check_database().await {
        // Open the connection pool and serve (not shown).
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
