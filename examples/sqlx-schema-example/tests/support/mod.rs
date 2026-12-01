//! Shared helpers for tests that need a PostgreSQL server.
//!
//! By default every test starts its own embedded PostgreSQL
//! ([`TestServer::start`]); the binaries are downloaded once and cached in
//! `~/.theseus`. The server is stopped and its data directory deleted when
//! the test ends, also when it fails, so no installed server is needed.
//! `SQLX_SCHEMA_TEST_POSTGRES_VERSION` picks the version (default `18`), e.g.
//! `14` to check an older major version. The framework itself works without
//! `uuidv7()`; the example application's tables use it, so on embedded
//! servers older than 18 the stand-in is installed in the private server's
//! `template1`.
//!
//! Set `SQLX_SCHEMA_TEST_DATABASE_URL` to a URL containing `{database}`, e.g.
//! `postgres://role:password@localhost/{database}`, to run against an
//! existing server instead (for example one with production's version and
//! extensions). The role needs only `LOGIN CREATEDB`. Database names there
//! get this test process's [`run_id`] appended, so several runs (other
//! machines, CI jobs, nextest's process per test) can share the server
//! without dropping each other's databases. On such a server older than 18
//! a stand-in `uuidv7()` is installed in a private template database
//! ([`STAND_IN_TEMPLATE_PREFIX`]) that test databases are created from, and
//! in the verifier's scratch base database; the server's `template1` is never
//! changed. (Only the example's tables need `uuidv7()`; the framework itself
//! supports PostgreSQL 13 and later.)

#![allow(dead_code)]

use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sqlx_schema::sqlx::postgres::PgConnectOptions;
use sqlx_schema::sqlx::{self, AssertSqlSafe, Connection, PgConnection};
use sqlx_schema::verify::{
    EmbeddedServer, EmbeddedServerSettings, ScratchServerSource, VerificationHooks, VerificationOptions,
};
use sqlx_schema::{FaultInjector, Runner, RunnerBuilder};
use sqlx_schema_example::ExampleVerificationHooks;

/// Environment variable naming an existing test server; must contain `{database}`.
pub const TEST_DATABASE_URL_VARIABLE: &str = "SQLX_SCHEMA_TEST_DATABASE_URL";

/// Environment variable with the embedded PostgreSQL version, e.g. `16`.
pub const TEST_POSTGRES_VERSION_VARIABLE: &str = "SQLX_SCHEMA_TEST_POSTGRES_VERSION";

/// The PostgreSQL server one test runs against.
pub struct TestServer {
    kind: TestServerKind,
}

enum TestServerKind {
    /// Started for this test; stopped when the last reference is dropped.
    Embedded(Box<EmbeddedServer>),
    /// The server named by [`TEST_DATABASE_URL_VARIABLE`].
    External { url_template: String },
}

impl TestServer {
    /// An embedded PostgreSQL 18 for this test, or the external server when
    /// [`TEST_DATABASE_URL_VARIABLE`] is set.
    pub async fn start() -> Arc<TestServer> {
        let kind = match std::env::var(TEST_DATABASE_URL_VARIABLE) {
            Ok(url_template) => TestServerKind::External { url_template },
            Err(_) => {
                let mut settings = EmbeddedServerSettings::default();
                if let Ok(version) = std::env::var(TEST_POSTGRES_VERSION_VARIABLE) {
                    settings.version = version;
                }
                let server = EmbeddedServer::start(settings)
                    .await
                    .unwrap_or_else(|error| panic!("{error} (or set {TEST_DATABASE_URL_VARIABLE})"));
                TestServerKind::Embedded(Box::new(server))
            }
        };
        let server = TestServer { kind };
        if matches!(server.kind, TestServerKind::Embedded(_)) && server.major_version().await < 18 {
            // The server is private to this test, so its template1 may change.
            let mut template = PgConnection::connect_with(&server.connect_options("template1")).await.unwrap();
            execute(&mut template, UUIDV7_STAND_IN_SQL.to_owned()).await;
            template.close().await.unwrap();
        }
        Arc::new(server)
    }

    /// The server's major version, e.g. 18.
    pub async fn major_version(&self) -> i32 {
        let mut administration = PgConnection::connect_with(&self.administration()).await.unwrap();
        let version: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
            .fetch_one(&mut administration)
            .await
            .unwrap();
        administration.close().await.unwrap();
        version / 10_000
    }

    pub fn connect_options(&self, database: &str) -> PgConnectOptions {
        match &self.kind {
            TestServerKind::Embedded(server) => server.connect_options(database),
            TestServerKind::External { url_template } => {
                PgConnectOptions::from_str(&url_template.replace("{database}", database)).unwrap()
            }
        }
    }

    pub fn administration(&self) -> PgConnectOptions {
        self.connect_options("postgres")
    }

    /// Verifier scratch databases on this server.
    pub fn scratch_source(&self) -> ScratchServerSource {
        ScratchServerSource::Existing { administration: Box::new(self.administration()) }
    }

    /// `options` plus the scratch setup this server needs: the `uuidv7()`
    /// stand-in on an external server older than 18.
    pub async fn verification_options(&self, options: VerificationOptions) -> VerificationOptions {
        let scratch_setup_sql = self.uuidv7_stand_in_template().await.map(|_| UUIDV7_STAND_IN_SQL.to_owned());
        VerificationOptions { scratch_setup_sql, ..options }
    }

    /// Drop and recreate database `name` (with [`run_id`] appended on an
    /// external server).
    pub async fn create_database(self: &Arc<Self>, name: &str) -> TestDatabase {
        let template = match self.uuidv7_stand_in_template().await {
            Some(template) => format!(" TEMPLATE \"{template}\""),
            None => String::new(),
        };
        let name = match self.kind {
            TestServerKind::Embedded(_) => name.to_owned(),
            TestServerKind::External { .. } => format!("{name}_{}", run_id()),
        };
        let mut administration = PgConnection::connect_with(&self.administration()).await.unwrap();
        drop_database(&mut administration, &name).await;
        execute(&mut administration, format!("CREATE DATABASE \"{name}\"{template}")).await;
        administration.close().await.unwrap();
        TestDatabase { name, server: Arc::clone(self) }
    }

    /// The template test databases must be created from, if any. Embedded
    /// servers have the stand-in in `template1` when they need it; on an
    /// external server older than 18 a template for this test process is
    /// created on first use. It cannot be dropped at process exit, so
    /// templates of runs older than [`STAND_IN_TEMPLATE_AGE`] are dropped
    /// then (their run id is a whole UUIDv7, which dates them).
    async fn uuidv7_stand_in_template(&self) -> Option<String> {
        static PREPARED: tokio::sync::OnceCell<Option<String>> = tokio::sync::OnceCell::const_new();
        if matches!(self.kind, TestServerKind::Embedded(_)) {
            return None;
        }
        PREPARED
            .get_or_init(|| async {
                let mut administration = PgConnection::connect_with(&self.administration()).await.unwrap();
                let version: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
                    .fetch_one(&mut administration)
                    .await
                    .unwrap();
                if version >= 180_000 {
                    administration.close().await.unwrap();
                    return None;
                }
                drop_old_stand_in_templates(&mut administration).await;
                let template = format!("{STAND_IN_TEMPLATE_PREFIX}{}", RUN.simple());
                execute(&mut administration, format!("CREATE DATABASE \"{template}\"")).await;
                administration.close().await.unwrap();

                let mut connection = PgConnection::connect_with(&self.connect_options(&template)).await.unwrap();
                execute(&mut connection, UUIDV7_STAND_IN_SQL.to_owned()).await;
                connection.close().await.unwrap();
                Some(template)
            })
            .await
            .clone()
    }
}

/// This test process's run: a UUIDv7, created on first use.
static RUN: std::sync::LazyLock<uuid::Uuid> = std::sync::LazyLock::new(uuid::Uuid::now_v7);

/// A short id of this test process, appended to database names on an
/// external server: the last 12 hex digits of [`RUN`], which are random.
pub fn run_id() -> String {
    let run = RUN.simple().to_string();
    run[run.len() - 12..].to_owned()
}

/// Drops stand-in templates of runs older than [`STAND_IN_TEMPLATE_AGE`];
/// newer ones may belong to runs still in progress.
async fn drop_old_stand_in_templates(administration: &mut PgConnection) {
    let names: Vec<String> = sqlx::query_scalar("SELECT datname::text FROM pg_database WHERE starts_with(datname, $1)")
        .bind(STAND_IN_TEMPLATE_PREFIX)
        .fetch_all(&mut *administration)
        .await
        .unwrap();
    for name in names {
        let created = name
            .strip_prefix(STAND_IN_TEMPLATE_PREFIX)
            .and_then(|run| uuid::Uuid::try_parse(run).ok())
            .and_then(|run| run.get_timestamp())
            .map(|timestamp| {
                let (seconds, nanoseconds) = timestamp.to_unix();
                std::time::UNIX_EPOCH + Duration::new(seconds, nanoseconds)
            });
        let old = created.and_then(|created| created.elapsed().ok()).is_some_and(|age| age > STAND_IN_TEMPLATE_AGE);
        if old {
            drop_database(administration, &name).await;
        }
    }
}

/// A database on a [`TestServer`], which it keeps running.
pub struct TestDatabase {
    pub name: String,
    server: Arc<TestServer>,
}

impl TestDatabase {
    /// A fresh database `name` on a new [`TestServer`].
    pub async fn create(name: &str) -> TestDatabase {
        TestServer::start().await.create_database(name).await
    }

    pub fn server(&self) -> &Arc<TestServer> {
        &self.server
    }

    pub fn connect_options(&self) -> PgConnectOptions {
        self.server.connect_options(&self.name)
    }

    pub async fn connect(&self) -> PgConnection {
        PgConnection::connect_with(&self.connect_options()).await.unwrap()
    }

    pub fn runner(&self) -> Runner {
        self.runner_builder().build().unwrap()
    }

    pub fn runner_with_fault(&self, injector: FaultInjector) -> Runner {
        self.runner_builder().fault_injector(Arc::new(injector)).build().unwrap()
    }

    /// A runner builder for this database and the example's catalog.
    pub fn runner_builder(&self) -> RunnerBuilder {
        Runner::builder(sqlx_schema_example::catalog().unwrap(), self.connect_options())
    }

    /// Run the example seed for `release` (as verification does).
    pub async fn seed(&self, release: &str) {
        let catalog = sqlx_schema_example::catalog().unwrap();
        let release = catalog.find_release(release).unwrap();
        let mut connection = self.connect().await;
        ExampleVerificationHooks.seed(&mut connection, release).await.unwrap();
        self.close(connection).await;
    }

    pub async fn count(&self, query: &str) -> i64 {
        let mut connection = self.connect().await;
        let value = sqlx::query_scalar(AssertSqlSafe(query.to_owned())).fetch_one(&mut connection).await.unwrap();
        self.close(connection).await;
        value
    }

    /// Like `count`, but `None` when the query fails (e.g. a column does not
    /// exist yet). Connects under the runner's application name, which the
    /// maintenance check ignores, so it can observe a running upgrade.
    pub async fn try_count(&self, query: &str) -> Option<i64> {
        let observer = self.connect_options().application_name(sqlx_schema::RUNNER_APPLICATION_NAME);
        let mut connection = PgConnection::connect_with(&observer).await.ok()?;
        let value = sqlx::query_scalar(AssertSqlSafe(query.to_owned())).fetch_one(&mut connection).await.ok();
        connection.close().await.ok();
        value
    }

    pub async fn has_column(&self, table: &str, column: &str) -> bool {
        let mut connection = self.connect().await;
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns WHERE table_name = $1 AND column_name = $2)",
        )
        .bind(table)
        .bind(column)
        .fetch_one(&mut connection)
        .await
        .unwrap();
        self.close(connection).await;
        exists
    }

    pub async fn has_table(&self, table: &str) -> bool {
        let mut connection = self.connect().await;
        let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(table)
            .fetch_one(&mut connection)
            .await
            .unwrap();
        self.close(connection).await;
        exists
    }

    /// Close a connection and wait until the server has ended its session, so
    /// the runner's maintenance check does not see it.
    pub async fn close(&self, connection: PgConnection) {
        connection.close().await.unwrap();
        self.wait_until_no_sessions().await;
    }

    /// Wait until no client session is connected to this database (autovacuum
    /// and other background workers are ignored).
    pub async fn wait_until_no_sessions(&self) {
        let mut administration = PgConnection::connect_with(&self.server.administration()).await.unwrap();
        let started = Instant::now();
        loop {
            let sessions: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = $1 AND backend_type = 'client backend'",
            )
            .bind(&self.name)
            .fetch_one(&mut administration)
            .await
            .unwrap();
            if sessions == 0 {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "sessions did not go away");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        administration.close().await.unwrap();
    }

    /// Wait until at least `count` client sessions are connected to this
    /// database, watching from the server's administration database so the
    /// watching adds no session of its own (a runner counts a busy session
    /// as one keeping the database out of maintenance mode).
    pub async fn wait_for_sessions(&self, count: i64) {
        let mut administration = PgConnection::connect_with(&self.server.administration()).await.unwrap();
        let started = Instant::now();
        loop {
            let sessions: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = $1 AND backend_type = 'client backend'",
            )
            .bind(&self.name)
            .fetch_one(&mut administration)
            .await
            .unwrap();
            if sessions >= count {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "the sessions did not come");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        administration.close().await.unwrap();
    }
}

impl Drop for TestDatabase {
    /// Drop the database on an external server, so runs leave nothing behind
    /// (an embedded server is deleted as a whole). `Drop` cannot be async, so
    /// this uses a short-lived runtime on its own thread; it also runs when
    /// the test failed.
    fn drop(&mut self) {
        if matches!(self.server.kind, TestServerKind::Embedded(_)) {
            return;
        }
        let administration = self.server.administration();
        let name = self.name.clone();
        let dropping = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let mut connection = PgConnection::connect_with(&administration).await.unwrap();
                drop_database(&mut connection, &name).await;
                connection.close().await.unwrap();
            });
        });
        // Do not turn a failing test's panic into an abort.
        let _ = dropping.join();
    }
}

/// `DROP DATABASE IF EXISTS … WITH (FORCE)`, retried while the server
/// refuses with `42501`: the test role lacks `pg_signal_backend`, so it cannot
/// terminate an autovacuum worker that is visiting the database.
async fn drop_database(administration: &mut PgConnection, name: &str) {
    let sql = format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)");
    let started = Instant::now();
    loop {
        match sqlx::raw_sql(AssertSqlSafe(sql.clone())).execute(&mut *administration).await {
            Ok(_) => return,
            Err(sqlx::Error::Database(error))
                if error.code().as_deref() == Some("42501") && started.elapsed() < Duration::from_secs(10) =>
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(error) => panic!("dropping database {name}: {error}"),
        }
    }
}

async fn execute(connection: &mut PgConnection, sql: String) {
    sqlx::raw_sql(AssertSqlSafe(sql)).execute(&mut *connection).await.unwrap();
}

/// Template databases holding the `uuidv7()` stand-in on external servers
/// older than 18 are named this followed by the run's UUIDv7.
pub const STAND_IN_TEMPLATE_PREFIX: &str = "sqlx_schema_test_template_";

/// How old a stand-in template must be before a later run drops it.
const STAND_IN_TEMPLATE_AGE: Duration = Duration::from_secs(6 * 60 * 60);

/// A time-ordered `uuidv7()` stand-in, also usable with `verify --scratch-setup`.
const UUIDV7_STAND_IN_SQL: &str = include_str!("../uuidv7_stand_in.sql");
