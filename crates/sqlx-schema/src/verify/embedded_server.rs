//! A PostgreSQL server started by the process itself, for verification and
//! tests that must not depend on an installed server.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use sqlx::postgres::PgConnectOptions;

use crate::error::Error;

/// Settings for an embedded server.
#[derive(Clone, Debug)]
pub struct EmbeddedServerSettings {
    /// Version requirement, e.g. `18` or `=18.1.0`. Pin the version
    /// production runs.
    pub version: String,
    /// Use an existing PostgreSQL installation instead of downloading one
    /// (for machines without internet access).
    pub installation_directory: Option<std::path::PathBuf>,
}

impl Default for EmbeddedServerSettings {
    /// The newest PostgreSQL 18, downloaded on first use and cached in
    /// `~/.theseus` (or bundled with the `embedded-bundled` feature).
    fn default() -> Self {
        EmbeddedServerSettings { version: "18".to_owned(), installation_directory: None }
    }
}

/// A running embedded PostgreSQL in a temporary data directory, on a free
/// port, with a superuser. It is stopped and its data directory removed when
/// the value is dropped (also when a test panics), or explicitly with
/// [`EmbeddedServer::stop`].
///
/// A process that is killed cannot clean up; the next [`EmbeddedServer::start`]
/// on the machine stops such orphaned servers and removes their directories
/// (see [`Workspace`]).
pub struct EmbeddedServer {
    // Declared before `workspace`: fields drop in order, and the server must
    // be stopped before its directory is removed. Only held for its `Drop`.
    server: postgresql_embedded::PostgreSQL,
    administration: PgConnectOptions,
    _workspace: Workspace,
}

impl EmbeddedServer {
    /// Install (if needed), initialise and start a server.
    ///
    /// The free port is found before the server binds it, so another process
    /// may take it in between. A failed start is therefore retried a few
    /// times, each with a new port and a new data directory (the library
    /// removes a temporary data directory when its server is dropped, and
    /// cannot change the port of an existing one).
    pub async fn start(settings: EmbeddedServerSettings) -> Result<Self, Error> {
        const START_ATTEMPTS: usize = 3;
        let version = postgresql_embedded::VersionReq::parse(&settings.version)
            .map_err(|error| embedded_failure("invalid version", &error))?;
        Workspace::remove_orphans();
        let mut attempt = 1;
        loop {
            match Self::start_once(&settings, version.clone()).await {
                Err(StartFailure::Start(_)) if attempt < START_ATTEMPTS => attempt += 1,
                Err(StartFailure::Start(error) | StartFailure::Other(error)) => return Err(error),
                Ok(server) => return Ok(server),
            }
        }
    }

    /// One attempt of [`EmbeddedServer::start`] on a new free port.
    async fn start_once(
        settings: &EmbeddedServerSettings,
        version: postgresql_embedded::VersionReq,
    ) -> Result<Self, StartFailure> {
        // Installation downloads and extracts into a shared directory; when
        // several servers start at once (parallel tests), only the first may
        // do that, and the others then find it installed.
        static SETUP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

        let other = |what: &str, error: &dyn std::fmt::Display| StartFailure::Other(embedded_failure(what, error));
        let port = free_loopback_port().map_err(|error| other("finding a free port", &error))?;
        let defaults = postgresql_embedded::Settings::default();
        let workspace = Workspace::create(&defaults).map_err(|error| other("creating its directory", &error))?;
        let mut embedded_settings = postgresql_embedded::Settings {
            version,
            port,
            timeout: Some(COMMAND_TIMEOUT),
            configuration: [("listen_addresses".to_owned(), "localhost".to_owned())].into(),
            data_dir: workspace.data_directory(),
            password_file: workspace.password_file(),
            ..defaults
        };
        if let Some(directory) = &settings.installation_directory {
            embedded_settings.installation_dir = directory.clone();
            embedded_settings.trust_installation_dir = true;
        }
        let mut server = postgresql_embedded::PostgreSQL::new(embedded_settings);
        {
            let _setup_guard = SETUP.lock().await;
            server.setup().await.map_err(|error| other("setup", &error))?;
        }
        workspace
            .record_pg_ctl(&server.settings().installation_dir)
            .map_err(|error| other("writing its directory", &error))?;
        server.start().await.map_err(|error| StartFailure::Start(embedded_failure("start", &error)))?;
        let administration = PgConnectOptions::from_str(&server.settings().url("postgres"))
            .map_err(|error| StartFailure::Other(Error::Database(error)))?;
        Ok(EmbeddedServer { server, administration, _workspace: workspace })
    }

    /// Connects to the `postgres` database as the superuser.
    pub fn administration(&self) -> &PgConnectOptions {
        &self.administration
    }

    /// Connects to `database` as the superuser.
    pub fn connect_options(&self, database: &str) -> PgConnectOptions {
        self.administration.clone().database(database)
    }

    /// Stop the server and report errors (dropping it stops it too, silently).
    pub async fn stop(self) -> Result<(), Error> {
        self.server.stop().await.map_err(|error| Error::Verification(format!("stopping embedded PostgreSQL: {error}")))
    }
}

/// The temporary directory of one embedded server: `data/` (the cluster),
/// `.pgpass` (the superuser password for `initdb`), `pg_ctl` (the path of the
/// `pg_ctl` that runs it) and [`OWNER_LOCK_FILE`].
///
/// `postgresql_embedded` itself would put the password file in a directory
/// of its own and leave that directory behind on every start. Here the
/// whole directory is removed when the server is dropped.
///
/// The owning process holds an exclusive lock on [`OWNER_LOCK_FILE`] for as
/// long as the server lives. The operating system releases it when the
/// process ends in any way, so a later process that *can* lock it knows the
/// owner was killed, and stops the orphaned server (Ctrl-C and `kill` do not
/// reach it: `pg_ctl` starts it detached) and removes the directory.
struct Workspace {
    directory: PathBuf,
    /// Open and locked until the workspace is dropped.
    owner_lock: Option<File>,
}

/// Marks a directory as an embedded server's [`Workspace`].
const OWNER_LOCK_FILE: &str = "sqlx-schema-embedded.lock";
/// Holds the path of the `pg_ctl` that can stop the server.
const PG_CTL_FILE: &str = "pg_ctl";
/// How old an unlocked [`Workspace`] without a server must be before it is
/// removed: long enough for an `initdb` that outlived its killed parent.
const UNSTARTED_ORPHAN_AGE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

impl Workspace {
    /// Takes over the empty temporary directory `defaults` created for the
    /// data directory and removes the one it created for the password file.
    fn create(defaults: &postgresql_embedded::Settings) -> std::io::Result<Self> {
        if let Some(password_directory) = defaults.password_file.parent() {
            // Only ever empty here; `remove_dir` refuses anything else.
            let _ = fs::remove_dir(password_directory);
        }
        let directory = defaults.data_dir.clone();
        fs::create_dir_all(&directory)?;
        let owner_lock = File::create(directory.join(OWNER_LOCK_FILE))?;
        owner_lock.try_lock().map_err(std::io::Error::other)?;
        Ok(Workspace { directory, owner_lock: Some(owner_lock) })
    }

    fn data_directory(&self) -> PathBuf {
        self.directory.join("data")
    }

    fn password_file(&self) -> PathBuf {
        self.directory.join(".pgpass")
    }

    /// Remembers where `pg_ctl` is, so an orphan can be stopped. Written
    /// after the lock is held, so a directory without this file is either
    /// still being set up or has no server to stop.
    /// A path that is not UTF-8 is not recorded; such an orphan is then
    /// left alone.
    fn record_pg_ctl(&self, installation_directory: &Path) -> std::io::Result<()> {
        let pg_ctl = installation_directory.join("bin").join(format!("pg_ctl{}", std::env::consts::EXE_SUFFIX));
        match pg_ctl.to_str() {
            Some(pg_ctl) => fs::write(self.directory.join(PG_CTL_FILE), pg_ctl),
            None => Ok(()),
        }
    }

    /// Stops the servers of killed processes and removes their directories.
    /// Best effort: anything that fails is left for the next start.
    ///
    /// A directory without a `pg_ctl` file belongs to a process killed
    /// before its server started (no server to stop), or to one that has
    /// created the lock file but not locked it yet; it is only removed once
    /// the lock file is older than [`UNSTARTED_ORPHAN_AGE`].
    fn remove_orphans() {
        let Ok(entries) = fs::read_dir(std::env::temp_dir()) else { return };
        for entry in entries.flatten() {
            let directory = entry.path();
            let Ok(lock) = File::open(directory.join(OWNER_LOCK_FILE)) else { continue };
            if lock.try_lock().is_err() {
                continue; // The owner is alive.
            }
            let pg_ctl = fs::read_to_string(directory.join(PG_CTL_FILE)).ok();
            let age = lock
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok());
            if pg_ctl.is_none() && age.is_none_or(|age| age < UNSTARTED_ORPHAN_AGE) {
                continue;
            }
            let data = directory.join("data");
            if let Some(pg_ctl) = pg_ctl
                && data.join("postmaster.pid").exists()
            {
                let _ = std::process::Command::new(&pg_ctl)
                    .args(["stop", "--mode=immediate", "--wait", "--pgdata"])
                    .arg(&data)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            drop(lock);
            let _ = fs::remove_dir_all(&directory);
        }
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        // Windows cannot remove a directory holding an open file.
        drop(self.owner_lock.take());
        let _ = fs::remove_dir_all(&self.directory);
    }
}

/// Why one start attempt failed: only a failed `pg_ctl start` (for instance
/// because the port was taken) is worth retrying.
enum StartFailure {
    Start(Error),
    Other(Error),
}

fn embedded_failure(what: &str, error: &dyn std::fmt::Display) -> Error {
    Error::Verification(format!("embedded PostgreSQL: {what}: {error}"))
}

/// How long `initdb` may take (the library's `Settings::timeout`). Generous
/// because initialising a cluster on slow disks, under virus scanning
/// (Windows) or while parallel tests start other servers takes well over the
/// library's default of 5 s.
///
/// Limits of `postgresql_embedded`/`postgresql_commands` 0.22: on Windows the
/// timeout is not applied to `pg_ctl` at all (there `pg_ctl --wait` gives up
/// after its own 60 s, or `PGCTLTIMEOUT`); a timed-out `initdb` is not
/// killed; and downloading PostgreSQL on first use has no timeout (it holds
/// the setup lock, so parallel starts wait for it).
const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// A free TCP port, found by binding to the loopback interface only.
///
/// With port 0, `postgresql_embedded` finds one by binding `0.0.0.0`, which
/// makes Windows Defender Firewall ask whether to allow every new executable
/// (each rebuilt test binary) to accept network connections. A loopback bind
/// does not. The server itself listens on `localhost` (its default
/// `listen_addresses`).
fn free_loopback_port() -> std::io::Result<u16> {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}
