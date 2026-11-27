//! The PostgreSQL versions the framework supports.

use sqlx::PgConnection;

use crate::error::Error;

/// Oldest supported major version. The verifier needs `DROP DATABASE ...
/// WITH (FORCE)` (13); the test suite runs on 13 through 18.
pub const MINIMUM_SERVER_MAJOR_VERSION: i32 = 13;

/// Refuse servers older than [`MINIMUM_SERVER_MAJOR_VERSION`] with a clear
/// message, before any SQL that would fail in a confusing way.
pub async fn check_server_version(connection: &mut PgConnection) -> Result<(), Error> {
    let (version_number, version): (i32, String) =
        sqlx::query_as("SELECT current_setting('server_version_num')::int, current_setting('server_version')")
            .fetch_one(&mut *connection)
            .await?;
    if version_number / 10_000 < MINIMUM_SERVER_MAJOR_VERSION {
        return Err(Error::UnsupportedServer { version, minimum_major_version: MINIMUM_SERVER_MAJOR_VERSION });
    }
    Ok(())
}
