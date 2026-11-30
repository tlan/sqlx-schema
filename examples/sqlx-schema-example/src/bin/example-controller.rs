//! The program that runs the database for the application: it knows where the
//! database is (here from its own setting, `EXAMPLE_DATABASE_URL`), migrates it
//! before the servers start, and offers the migration operations to
//! administrators under its own command line. It parses its arguments itself;
//! the ready-made migration command line only gets what follows `migrations`.
//!
//! ```text
//! example-controller start                      migrate to this build's release
//! example-controller migrations status          (or check, plan, upgrade, downgrade, ...)
//! ```

use std::process::ExitCode;
use std::str::FromStr;

use sqlx_schema::cli::MigrationCli;
use sqlx_schema::sqlx::postgres::PgConnectOptions;
use sqlx_schema::{Runner, StartupPolicy};

/// The program's own errors (configuration, its database) next to the
/// migration library's.
type ProgramResult<T> = Result<T, Box<dyn std::error::Error>>;

fn database() -> ProgramResult<PgConnectOptions> {
    let url = std::env::var("EXAMPLE_DATABASE_URL").map_err(|_| "set EXAMPLE_DATABASE_URL")?;
    Ok(PgConnectOptions::from_str(&url)?)
}

/// Start PostgreSQL with the right settings (not shown), then bring the
/// database to this build's release before any server connects.
async fn start() -> ProgramResult<()> {
    let runner = Runner::builder(sqlx_schema_example::catalog()?, database()?).build()?;
    let outcome = runner.ensure_ready(StartupPolicy::Upgrade).await?;
    println!("{outcome}");
    println!("database ready at {}; starting servers", runner.target_release());
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    // OsString: an argument that is not valid UTF-8 reaches the migration
    // command line (which reports it) instead of panicking here.
    let mut arguments = std::env::args_os().skip(1);
    match arguments.next().as_ref().and_then(|argument| argument.to_str()) {
        Some("start") => match start().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("error: {error}");
                ExitCode::FAILURE
            }
        },
        Some("migrations") => {
            let (options, catalog) = match (database(), sqlx_schema_example::catalog()) {
                (Ok(options), Ok(catalog)) => (options, catalog),
                (Err(error), _) => {
                    eprintln!("error: {error}");
                    return ExitCode::FAILURE;
                }
                (_, Err(error)) => {
                    eprintln!("error: {error}");
                    return ExitCode::FAILURE;
                }
            };
            MigrationCli::new(catalog)
                .connect_options(options)
                .run_with_args(std::iter::once("example-controller migrations".into()).chain(arguments))
                .await
        }
        _ => {
            eprintln!("usage: example-controller start | migrations <command>");
            ExitCode::from(2)
        }
    }
}
