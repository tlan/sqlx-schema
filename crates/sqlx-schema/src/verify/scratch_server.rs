//! A PostgreSQL server for throwaway verification databases: either an
//! existing server, or an embedded one started for the run.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use sqlx::postgres::PgConnectOptions;
use sqlx::{AssertSqlSafe, Connection, PgConnection};

use crate::error::Error;
use crate::server_version::check_server_version;
use crate::state::StateTables;
#[cfg(feature = "embedded")]
use crate::verify::embedded_server::{EmbeddedServer, EmbeddedServerSettings};

/// SQLSTATE `insufficient_privilege`.
const INSUFFICIENT_PRIVILEGE: &str = "42501";

/// Every scratch database name starts with this, followed by the run's
/// UUIDv7 in simple form (32 hex digits).
const NAME_PREFIX: &str = "migration_verify_";

/// Scratch databases of runs older than this are dropped when a verifier
/// starts on the same server: they were left by a run that was killed
/// (or whose clean-up failed). Generous, because the age comes from the
/// UUIDv7 in the name, i.e. from the clock of the machine that ran it.
const LEFTOVER_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Where verification databases are created. `Debug` never shows the
/// password.
#[derive(Clone)]
#[non_exhaustive]
pub enum ScratchServerSource {
    /// An existing server. `administration` connects to a maintenance
    /// database such as `postgres` with a role that may create databases.
    /// The most accurate choice: same version, collations and extensions as
    /// production.
    Existing {
        /// Connects to the maintenance database; scratch databases use the
        /// same server and role.
        administration: Box<PgConnectOptions>,
    },
    /// Start an embedded PostgreSQL for the duration of the run. For tests
    /// only: enable the `embedded` feature in `[dev-dependencies]`, never in a
    /// crate that is deployed.
    #[cfg(feature = "embedded")]
    Embedded(EmbeddedServerSettings),
}

impl std::fmt::Debug for ScratchServerSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScratchServerSource::Existing { administration } => formatter
                .debug_struct("Existing")
                .field("administration", &crate::connection::Redacted(administration))
                .finish(),
            #[cfg(feature = "embedded")]
            ScratchServerSource::Embedded(settings) => formatter.debug_tuple("Embedded").field(settings).finish(),
        }
    }
}

/// A scratch database created by [`ScratchServer`].
#[derive(Clone, Debug)]
pub struct ScratchDatabase {
    /// Database name, `migration_verify_<run UUIDv7>_<number>` (or `_base`).
    pub name: String,
    /// What the database is used for, for messages.
    pub purpose: String,
}

/// Creates, copies and drops scratch databases.
pub struct ScratchServer {
    administration: PgConnectOptions,
    name_prefix: String,
    /// Empty databases are copied from this one when set (see [`ScratchServer::prepare_base`]).
    base: Option<ScratchDatabase>,
    next_number: AtomicUsize,
    created: Mutex<Vec<String>>,
    #[cfg(feature = "embedded")]
    embedded: Option<EmbeddedServer>,
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

impl std::fmt::Debug for ScratchServer {
    /// The server, without the password.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScratchServer")
            .field("administration", &crate::connection::Redacted(&self.administration))
            .field("name_prefix", &self.name_prefix)
            .finish_non_exhaustive()
    }
}

impl ScratchServer {
    /// Connect to an existing server (checking its version) or start an
    /// embedded one. Scratch database names contain a new UUIDv7, so
    /// verifiers in other processes, containers or machines can share a
    /// server. On an existing server, scratch databases of runs older than
    /// a day (`LEFTOVER_AGE`) are dropped first (best effort).
    pub async fn start(source: ScratchServerSource) -> Result<Self, Error> {
        let name_prefix = format!("{NAME_PREFIX}{}", uuid::Uuid::now_v7().simple());
        match source {
            ScratchServerSource::Existing { administration } => {
                let mut connection = PgConnection::connect_with(&administration).await?;
                let checked = check_server_version(&mut connection).await;
                let leftovers = match checked {
                    Ok(()) => leftover_databases(&mut connection).await,
                    Err(_) => Vec::new(),
                };
                let _ = connection.close().await;
                checked?;
                let server = ScratchServer {
                    administration: *administration,
                    name_prefix,
                    base: None,
                    next_number: AtomicUsize::new(1),
                    created: Mutex::new(Vec::new()),
                    #[cfg(feature = "embedded")]
                    embedded: None,
                };
                for name in leftovers {
                    // Another role's database, or one in use: leave it.
                    let _ = server.drop_database_named(&name).await;
                }
                Ok(server)
            }
            #[cfg(feature = "embedded")]
            ScratchServerSource::Embedded(settings) => Self::start_embedded(settings, name_prefix).await,
        }
    }

    #[cfg(feature = "embedded")]
    async fn start_embedded(settings: EmbeddedServerSettings, name_prefix: String) -> Result<Self, Error> {
        let server = EmbeddedServer::start(settings).await?;
        Ok(ScratchServer {
            administration: server.administration().clone(),
            name_prefix,
            base: None,
            next_number: AtomicUsize::new(1),
            created: Mutex::new(Vec::new()),
            embedded: Some(server),
        })
    }

    fn next_name(&self) -> String {
        format!("{}_{}", self.name_prefix, self.next_number.fetch_add(1, Ordering::SeqCst))
    }

    async fn administration_connection(&self) -> Result<PgConnection, Error> {
        Ok(PgConnection::connect_with(&self.administration).await?)
    }

    async fn execute_administration(&self, sql: String) -> Result<(), Error> {
        let mut connection = self.administration_connection().await?;
        let result = sqlx::raw_sql(AssertSqlSafe(sql)).execute(&mut connection).await;
        let _ = connection.close().await;
        result?;
        Ok(())
    }

    /// `DROP DATABASE IF EXISTS … WITH (FORCE)`, retried while the server
    /// refuses to terminate a backend we may not signal.
    ///
    /// `WITH (FORCE)` terminates every other backend in the database, but a
    /// role without `pg_signal_backend` may only terminate its own sessions.
    /// Autovacuum workers often visit a freshly loaded scratch database and
    /// make the drop fail with `42501 insufficient_privilege`; they finish
    /// quickly, so a few short retries are enough.
    async fn drop_database_named(&self, name: &str) -> Result<(), Error> {
        const ATTEMPTS: u32 = 20;
        const PAUSE: Duration = Duration::from_millis(100);
        let sql = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", quote_identifier(name));
        let mut attempt = 1;
        loop {
            match self.execute_administration(sql.clone()).await {
                Err(Error::Database(sqlx::Error::Database(error)))
                    if error.code().as_deref() == Some(INSUFFICIENT_PRIVILEGE) && attempt < ATTEMPTS =>
                {
                    attempt += 1;
                    tokio::time::sleep(PAUSE).await;
                }
                result => return result,
            }
        }
    }

    fn remember(&self, name: &str) {
        self.created.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(name.to_owned());
    }

    /// Create a private base database, run `setup_sql` in it (e.g.
    /// `CREATE EXTENSION ...` for extensions production databases have), and
    /// copy every later empty database from it. The server's `template1` is
    /// never changed.
    pub async fn prepare_base(&mut self, setup_sql: &str) -> Result<(), Error> {
        let base = ScratchDatabase {
            name: format!("{}_base", self.name_prefix),
            purpose: "base for empty databases".to_owned(),
        };
        self.execute_administration(format!("CREATE DATABASE {}", quote_identifier(&base.name))).await?;
        self.remember(&base.name);
        let mut connection = self.connect(&base).await?;
        let result = sqlx::raw_sql(AssertSqlSafe(setup_sql.to_owned())).execute(&mut connection).await;
        let _ = connection.close().await;
        result.map_err(|error| Error::Verification(format!("scratch setup SQL failed: {error}")))?;
        self.base = Some(base);
        Ok(())
    }

    /// An empty database with the bookkeeping tables.
    pub async fn create_empty(&self, purpose: impl Into<String>) -> Result<ScratchDatabase, Error> {
        let database = ScratchDatabase { name: self.next_name(), purpose: purpose.into() };
        let template =
            self.base.as_ref().map(|base| format!(" TEMPLATE {}", quote_identifier(&base.name))).unwrap_or_default();
        self.execute_administration(format!("CREATE DATABASE {}{template}", quote_identifier(&database.name))).await?;
        self.remember(&database.name);
        let mut connection = self.connect(&database).await?;
        StateTables::create(&mut connection).await?;
        let _ = connection.close().await;
        Ok(database)
    }

    /// A copy of `template`. Nobody may be connected to the template.
    pub async fn copy(&self, template: &ScratchDatabase, purpose: impl Into<String>) -> Result<ScratchDatabase, Error> {
        let database = ScratchDatabase { name: self.next_name(), purpose: purpose.into() };
        self.execute_administration(format!(
            "CREATE DATABASE {} TEMPLATE {}",
            quote_identifier(&database.name),
            quote_identifier(&template.name)
        ))
        .await?;
        self.remember(&database.name);
        Ok(database)
    }

    /// What the names of the databases this server creates start with
    /// (`migration_verify_<UUIDv7>`), to find them on a shared server.
    pub fn name_prefix(&self) -> &str {
        &self.name_prefix
    }

    /// Drop `database`, terminating sessions still connected to it.
    pub async fn drop_database(&self, database: &ScratchDatabase) -> Result<(), Error> {
        self.drop_database_named(&database.name).await?;
        self.created.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|name| name != &database.name);
        Ok(())
    }

    /// Connect options for `database`, with the administration role.
    pub fn connect_options(&self, database: &ScratchDatabase) -> PgConnectOptions {
        self.administration.clone().database(&database.name)
    }

    /// Open a connection to `database`.
    pub async fn connect(&self, database: &ScratchDatabase) -> Result<PgConnection, Error> {
        Ok(PgConnection::connect_with(&self.connect_options(database)).await?)
    }

    /// Drop every database this server created, and stop an embedded server.
    /// Keeps going after a failure and reports every one.
    pub async fn shutdown(self) -> Result<(), Error> {
        let names: Vec<String> =
            self.created.lock().unwrap_or_else(std::sync::PoisonError::into_inner).drain(..).collect();
        let mut failures = Vec::new();
        for name in names {
            if let Err(error) = self.drop_database_named(&name).await {
                failures.push(format!("dropping {name}: {error}"));
            }
        }
        #[cfg(feature = "embedded")]
        if let Some(server) = self.embedded
            && let Err(error) = server.stop().await
        {
            failures.push(error.to_string());
        }
        if failures.is_empty() { Ok(()) } else { Err(Error::Verification(failures.join("; "))) }
    }
}

/// Scratch databases on the server whose name carries a UUIDv7 older than
/// [`LEFTOVER_AGE`]. Names from other schemes (older versions used the
/// process id) are never matched.
async fn leftover_databases(connection: &mut PgConnection) -> Vec<String> {
    let names: Vec<String> = sqlx::query_scalar("SELECT datname::text FROM pg_database WHERE starts_with(datname, $1)")
        .bind(NAME_PREFIX)
        .fetch_all(connection)
        .await
        .unwrap_or_default();
    names.into_iter().filter(|name| is_leftover(name, std::time::SystemTime::now())).collect()
}

/// Whether `name` is `migration_verify_<UUIDv7>…` from a run older than
/// [`LEFTOVER_AGE`] at `now`.
fn is_leftover(name: &str, now: std::time::SystemTime) -> bool {
    let Some(run) = name.strip_prefix(NAME_PREFIX).and_then(|rest| rest.get(..32)) else { return false };
    let Ok(run) = uuid::Uuid::try_parse(run) else { return false };
    let Some(timestamp) = run.get_timestamp() else { return false };
    let (seconds, nanoseconds) = timestamp.to_unix();
    let created = std::time::UNIX_EPOCH + Duration::new(seconds, nanoseconds);
    now.duration_since(created).is_ok_and(|age| age > LEFTOVER_AGE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_old_scratch_databases_are_leftovers() {
        let now = std::time::SystemTime::now();
        let name_at = |time: std::time::SystemTime| {
            let since_epoch = time.duration_since(std::time::UNIX_EPOCH).unwrap();
            let timestamp =
                uuid::Timestamp::from_unix(uuid::NoContext, since_epoch.as_secs(), since_epoch.subsec_nanos());
            format!("{NAME_PREFIX}{}_3", uuid::Uuid::new_v7(timestamp).simple())
        };
        assert!(is_leftover(&name_at(now - Duration::from_secs(25 * 60 * 60)), now));
        assert!(!is_leftover(&name_at(now - Duration::from_secs(60 * 60)), now));
        assert!(!is_leftover(&name_at(now + Duration::from_secs(60)), now));
        assert!(!is_leftover("migration_verify_1234_1_3", now));
        assert!(!is_leftover("migration_verify_", now));
        assert!(!is_leftover("production", now));
    }
}
