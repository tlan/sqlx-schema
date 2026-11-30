//! A PostgreSQL server started by the process itself, for verification and
//! tests that must not depend on an installed server.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use sqlx::postgres::PgConnectOptions;

use crate::error::{Error, FileContext};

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
/// (see `Workspace`).
pub struct EmbeddedServer {
    // Declared before `workspace`: fields drop in order, and the server must
    // be stopped before its directory is removed. Only held for its `Drop`.
    server: postgresql_embedded::PostgreSQL,
    administration: PgConnectOptions,
    _workspace: Workspace,
}

impl std::fmt::Debug for EmbeddedServer {
    /// Where it listens, without the password.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EmbeddedServer")
            .field("administration", &crate::connection::Redacted(&self.administration))
            .finish_non_exhaustive()
    }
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
        workspace.remove_orphans();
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
    fn create(defaults: &postgresql_embedded::Settings) -> Result<Self, Error> {
        if let Some(password_directory) = defaults.password_file.parent() {
            // Only ever empty here; `remove_dir` refuses anything else.
            let _ = fs::remove_dir(password_directory);
        }
        let directory = defaults.data_dir.clone();
        fs::create_dir_all(&directory).at(&directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).at(&directory)?;
        }
        let lock_path = directory.join(OWNER_LOCK_FILE);
        let owner_lock = File::create(&lock_path).at(&lock_path)?;
        owner_lock.try_lock().map_err(std::io::Error::other).at(&lock_path)?;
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
    fn record_pg_ctl(&self, installation_directory: &Path) -> Result<(), Error> {
        let pg_ctl = installation_directory.join("bin").join(format!("pg_ctl{}", std::env::consts::EXE_SUFFIX));
        let record = self.directory.join(PG_CTL_FILE);
        match pg_ctl.to_str() {
            Some(pg_ctl) => fs::write(&record, pg_ctl).at(&record),
            None => Ok(()),
        }
    }

    /// Stops the servers of killed processes and removes their directories,
    /// next to this workspace (the system's temporary directory). Best
    /// effort: anything that fails is left for the next start.
    fn remove_orphans(&self) {
        if let Some(parent) = self.directory.parent() {
            OrphanSearch::for_workspace(&self.directory).remove_orphans_in(parent);
        }
    }
}

/// What [`OrphanSearch::is_own`] expects to find.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    File,
    Directory,
}

impl Entry {
    fn matches(self, metadata: &fs::Metadata) -> bool {
        match self {
            Entry::File => metadata.is_file(),
            Entry::Directory => metadata.is_dir(),
        }
    }
}

/// Finds the workspaces of killed processes of the same user.
///
/// The temporary directory is shared by every user of the machine (`/tmp`),
/// so only directories that this user created can be trusted: anyone could
/// plant a directory with a lock file and a `pg_ctl` file naming a program
/// of theirs. On Unix a workspace must be a real directory (not a symbolic
/// link) owned by the same user and private to it (like this process's own
/// workspace, mode 0700), and its `pg_ctl` file a regular file owned by the
/// user; the program it names must be called `pg_ctl` in a `bin` directory.
/// (On Windows the temporary directory is per user.)
struct OrphanSearch {
    /// The owner of this process's own workspace.
    #[cfg(unix)]
    user: Option<u32>,
}

impl OrphanSearch {
    fn for_workspace(own_workspace: &Path) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            OrphanSearch { user: fs::symlink_metadata(own_workspace).ok().map(|metadata| metadata.uid()) }
        }
        #[cfg(not(unix))]
        {
            let _ = own_workspace;
            OrphanSearch {}
        }
    }

    /// Whether `path` is an `entry` of that kind (never a symbolic link)
    /// created by this user, and, for a directory, private to the user.
    #[cfg(unix)]
    fn is_own(&self, path: &Path, entry: Entry) -> bool {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let Some(user) = self.user else { return false };
        let Ok(metadata) = fs::symlink_metadata(path) else { return false };
        // Nobody else can add or replace files in a directory that is the
        // user's and private, so files inside only need the right owner.
        entry.matches(&metadata)
            && metadata.uid() == user
            && (entry == Entry::File || metadata.permissions().mode() & 0o077 == 0)
    }

    #[cfg(not(unix))]
    fn is_own(&self, path: &Path, entry: Entry) -> bool {
        fs::symlink_metadata(path).is_ok_and(|metadata| entry.matches(&metadata))
    }

    /// Whether other users cannot rename or replace this user's entries in
    /// `parent` between the checks and their use: not world-writable, or
    /// sticky (as `/tmp` is). A `TMPDIR` that anyone may change is not scanned.
    fn entries_stay_put(parent: &Path) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            const STICKY: u32 = 0o1000;
            fs::metadata(parent).is_ok_and(|metadata| {
                let mode = metadata.permissions().mode();
                mode & 0o002 == 0 || mode & STICKY != 0
            })
        }
        #[cfg(not(unix))]
        {
            let _ = parent;
            true
        }
    }

    /// The `pg_ctl` recorded in a workspace, if it can be trusted to run.
    fn recorded_pg_ctl(&self, directory: &Path) -> Option<PathBuf> {
        let record = directory.join(PG_CTL_FILE);
        if !self.is_own(&record, Entry::File) {
            return None;
        }
        let pg_ctl = PathBuf::from(fs::read_to_string(record).ok()?);
        let expected_name = format!("pg_ctl{}", std::env::consts::EXE_SUFFIX);
        let in_bin = pg_ctl.parent().and_then(Path::file_name).is_some_and(|name| name == "bin");
        (pg_ctl.is_absolute() && in_bin && pg_ctl.file_name().is_some_and(|name| name == expected_name.as_str()))
            .then_some(pg_ctl)
    }

    /// A directory without a `pg_ctl` file belongs to a process killed
    /// before its server started (no server to stop), or to one that has
    /// created the lock file but not locked it yet; it is only removed once
    /// the lock file is older than [`UNSTARTED_ORPHAN_AGE`].
    fn remove_orphans_in(&self, parent: &Path) {
        if !Self::entries_stay_put(parent) {
            return;
        }
        let Ok(entries) = fs::read_dir(parent) else { return };
        for entry in entries.flatten() {
            let directory = entry.path();
            if !self.is_own(&directory, Entry::Directory) || !self.is_own(&directory.join(OWNER_LOCK_FILE), Entry::File)
            {
                continue;
            }
            let Ok(lock) = File::open(directory.join(OWNER_LOCK_FILE)) else { continue };
            if lock.try_lock().is_err() {
                continue; // The owner is alive.
            }
            let pg_ctl = self.recorded_pg_ctl(&directory);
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

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// A directory that looks like an orphaned workspace, with a `pg_ctl`
    /// file naming `bin/pg_ctl` under it: a script that leaves a marker file
    /// next to the directory.
    fn plant_orphan(parent: &Path, name: &str, mode: u32) -> (PathBuf, PathBuf) {
        let directory = parent.join(name);
        let bin = directory.join("payload").join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(directory.join("data")).unwrap();
        fs::write(directory.join("data").join("postmaster.pid"), "1").unwrap();
        fs::write(directory.join(OWNER_LOCK_FILE), "").unwrap();
        let marker = parent.join(format!("{name}.ran"));
        let pg_ctl = bin.join("pg_ctl");
        fs::write(&pg_ctl, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        fs::set_permissions(&pg_ctl, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(directory.join(PG_CTL_FILE), pg_ctl.to_str().unwrap()).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(mode)).unwrap();
        (directory, marker)
    }

    /// A fresh parent directory with this process's own (private) workspace in it.
    fn scratch_parent(name: &str) -> (PathBuf, OrphanSearch) {
        let parent = std::env::temp_dir().join(format!("sqlx-schema-orphan-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&parent);
        let own = parent.join("own");
        fs::create_dir_all(&own).unwrap();
        fs::set_permissions(&own, fs::Permissions::from_mode(0o700)).unwrap();
        (parent, OrphanSearch::for_workspace(&own))
    }

    #[test]
    fn only_private_directories_of_the_same_user_are_treated_as_orphans() {
        let (parent, search) = scratch_parent("private");
        // Readable by others, as anything another user plants must be for
        // us to open it: never run, never removed.
        let (shared, shared_marker) = plant_orphan(&parent, "shared", 0o755);
        // A private orphan, and a symbolic link to another one.
        let (private, private_marker) = plant_orphan(&parent, "private", 0o700);
        let (linked, linked_marker) = plant_orphan(&parent.join("own"), "linked", 0o700);
        std::os::unix::fs::symlink(&linked, parent.join("link")).unwrap();

        search.remove_orphans_in(&parent);
        assert!(!shared_marker.exists() && shared.exists(), "a shared directory is left alone");
        assert!(private_marker.exists() && !private.exists(), "the private orphan is stopped and removed");
        assert!(!linked_marker.exists() && linked.exists(), "a symbolic link is not followed");
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn a_shared_directory_without_the_sticky_bit_is_not_scanned() {
        let (parent, search) = scratch_parent("not_sticky");
        let (private, marker) = plant_orphan(&parent, "private", 0o700);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o777)).unwrap();
        search.remove_orphans_in(&parent);
        assert!(!marker.exists() && private.exists(), "nothing is run or removed");
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o1777)).unwrap();
        search.remove_orphans_in(&parent);
        assert!(marker.exists() && !private.exists(), "sticky, like /tmp: cleaned up");
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn a_recorded_program_not_named_bin_pg_ctl_is_not_run() {
        let (parent, search) = scratch_parent("name");
        let (directory, marker) = plant_orphan(&parent, "renamed", 0o700);
        let bin = directory.join("payload").join("bin");
        fs::rename(bin.join("pg_ctl"), bin.join("evil.sh")).unwrap();
        fs::write(directory.join(PG_CTL_FILE), bin.join("evil.sh").to_str().unwrap()).unwrap();

        search.remove_orphans_in(&parent);
        assert!(!marker.exists(), "only bin/pg_ctl is ever run");
        let _ = fs::remove_dir_all(&parent);
    }
}
