# sqlx-schema

PostgreSQL migrations as a release tree.

A Rust framework for migrating large PostgreSQL databases in maintenance
windows, with patch branches, squashed migrations, crash recovery and
built-in verification. It needs Rust 1.94 or newer, depends on sqlx 0.9
only, and supports PostgreSQL 13 and newer (the test suite runs on 13 through 18; older servers
are refused with a clear message).

| Crate | Path | Purpose |
|---|---|---|
| `sqlx-schema` | `crates/sqlx-schema` | The engine: catalog, planning, runner, verification, squash, CLI. |
| `sqlx-schema-macros` | `crates/sqlx-schema-macros` | `embed_migrations!`, re-exported by `sqlx-schema` (procedural macros need their own crate). |
| `sqlx-schema-layout` | `crates/sqlx-schema-layout` | The on-disk layout (migration directories, `releases.toml`, `migration.toml`), shared by the macro and the runtime; re-exported as `sqlx_schema::layout`. |
| `sqlx-schema-example` | `examples/sqlx-schema-example` | A complete example application with tests. Copy its layout. |

`DESIGN.md` explains the decisions and the measured PostgreSQL facts they
rest on (`xmin`, savepoints, multi-statement SQL).

## Concepts

**Migration**: a directory of SQL files plus optional Rust code.

```text
migrations/r2_0001_split_name/
  up.pre.sql        pre phase (more files: up.pre.2.sql, up.pre.3.sql, ...)
  up.post.sql       post phase (optional)
  up.abort.sql      undoes up.pre when a half-done migration is aborted (optional)
  down.pre.sql      the same for the down direction (optional)
  migration.toml    dependencies the SQL does not show (optional, see below)
```

Anything else in a migration directory is a compile error, so a misnamed
file is never silently ignored; only editor and system files (dotfiles,
backups ending in `~`, `Thumbs.db`, `desktop.ini`) are skipped. Migration
files are stored with LF line endings (`.gitattributes`), and the checksum
ignores CRLF and a byte order mark either way.

Each direction runs in one of two modes:

* `ExecutionMode::SingleTransaction`: pre files, code and post files in one
  transaction. A failure rolls back everything.
* `ExecutionMode::Phased { resumable, abortable }`: pre files in one
  transaction, code with its own batch transactions, post files in one
  transaction. Each phase is recorded in the same transaction as its work, so
  after a crash or power loss the migration can be **resumed** (the code continues
  from its checkpoint) or **aborted** (the code's `abort` step and
  `up.abort.sql` return to the state before the migration).

**Release**: a parent release plus the migrations it adds. A release's lineage is
the migrations of every release from the root down to it. Patch branches are
siblings in the tree, and `development` holds unreleased migrations:

```text
R1 ── R1p1 ── R1p2 ─┬── R1p3
                    └── R2 ── R2p1 ── R3 ── development
```

**Dependencies**: a migration needs only the migrations it actually builds
on, not every one with a lower number. Dependencies the SQL does not show,
typically because the migration's Rust code reads what another migration
wrote, are declared in its `migration.toml`, with a reason:

```toml
[[depends_on]]
migration = "r2_0001_split_name"
reason = "the code reads person.first_name and last_name, which r2_0001 fills"
```

A dependency must run earlier on the same release line; the catalog refuses
anything else. A backport copy made by `release propose` also records
`copy_of = "<original>"` there, and runs with the original's
`MigrationDefinition` unless it has its own. Dependencies visible in the SQL are found by analysing it
with PostgreSQL's own parser (`pg_query`), without a database: a migration
that uses or changes a table, column, index, type, ... depends on the
earlier migrations that created or changed it. Statements the analysis
cannot see into (`DO` blocks, function bodies, `CASCADE`, Rust code) are
listed for review by hand; `dependencies` shows the whole graph.

The analysis sees which objects migrations create and use, not what data
they leave behind: a backfill `UPDATE` followed by `ALTER COLUMN ... SET NOT
NULL` in a later migration looks independent. Declare such dependencies in
the later migration's `migration.toml`.

**Satisfies**: links a backported fix to its forward-port on another line, so
it never runs twice. With `r1p3_fix` satisfying `r2p1_fix`, a database at
R1p3 upgrades to R3 with R2's migrations and R3's migrations but skips `r2p1_fix`.

The upgrade plan is the target's lineage minus the migrations already applied or
satisfied, in lineage order. The tool refuses when a database is on another
line that the target does not cover (e.g. R1p3, released after R2, cannot go
to R2; it needs R2p1), and `releases`/`verify` report releases left without a
way to the newest release (a missing forward-port).

## Using it in an application

Applications depend on `sqlx-schema` only.

```toml
# migrations/releases.toml: the release tree, in release order
[[release]]
name = "R1"
migrations = ["r1_0001_create_person"]

[[release]]
name = "R2"
parent = "R1"
migrations = ["r2_0001_split_name"]

[development]          # unreleased work on top of the main head
parent = "R2"
migrations = []

# [[satisfies]]        # a backported fix and its forward-port
# applied_migration = "r1p1_0001_fix"
# makes_unnecessary = "r2p1_0001_fix"
```

```rust
// src/lib.rs
// Every directory under `migrations/` (next to Cargo.toml) and releases.toml,
// embedded at compile time. A misnamed SQL file, a migration missing from
// releases.toml, or a listed migration without a directory is a compile error.
pub static EMBEDDED_MIGRATIONS: EmbeddedMigrations = sqlx_schema::embed_migrations!("migrations");

// How migrations run, where it differs from the default (single transaction, no code).
pub static MIGRATION_DEFINITIONS: &[MigrationDefinition] = &[MigrationDefinition {
    up: ExecutionMode::Phased { resumable: true, abortable: true },
    code: Some(|| Box::new(SplitName)),
    ..MigrationDefinition::defaults("r2_0001_split_name")
}];

pub fn catalog() -> Arc<MigrationCatalog> {
    /* MigrationCatalog::build(CatalogDefinition { embedded: EMBEDDED_MIGRATIONS,
       migration_definitions: MIGRATION_DEFINITIONS }) once */
}
```

```rust
// build.rs: edits of existing SQL files and releases.toml trigger a rebuild
// on their own; this makes Cargo also rebuild when a file is added.
fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
```

```rust
// src/bin/migrations.rs
#[tokio::main]
async fn main() -> ExitCode {
    sqlx_schema::cli::run_command_line(my_migrations::catalog(), Arc::new(MyVerificationHooks)).await
}
```

Migration code implements `MigrationCode` (`up`, `down`, `abort`). In phased mode it
commits in batches, saves a checkpoint in each batch's transaction
(`context.save_checkpoint`) and reports each commit with
`context.batch_committed()`; see `examples/sqlx-schema-example/src/migrations/`.

The catalog is validated when it is built (and should be in a unit test):
unknown or unlisted migrations, invalid trees, phased migrations that can neither
resume nor abort, abort files without `abortable`, and similar mistakes.

### Using the library directly

The command line is a thin layer over two types, both built with builders.

**`Runner`** applies the catalog to one database:

```rust
let runner = Runner::builder(catalog.clone(), PgConnectOptions::from_str(&database_url)?)
    .lock_timeout(Some(Duration::from_secs(10))) // default 60 s; None waits indefinitely
    .disconnect_other_sessions(true)              // default false: refuse while others are connected
    .build()?;

let status = runner.status().await?;              // release, applied and half-done migrations
let plan = runner.plan(Some("R3")).await?;        // what an upgrade would run (None: newest release)
let outcome = runner.upgrade(None).await?;        // also: revert(n), resume(), abort()
```

Other setters: `administration_database` (where the run lock lives, default
`postgres`), `fault_injector` (simulated crashes, for tests), and `options` to
pass a whole `RunnerOptions`.

**`Verifier`** builds releases on scratch databases and checks every upgrade
path:

```rust
let verifier = Verifier::builder(catalog.clone(), ScratchServerSource::Existing {
        administration: Box::new(PgConnectOptions::from_str("postgres://user@host/postgres")?),
    })
    .hooks(Arc::new(MyVerificationHooks)) // default: no hooks
    .crash_checks(true)                   // default false
    .start()
    .await?;
let report = verifier.run().await;        // also: verify_squash(..), stamp(..)
verifier.shutdown().await?;               // drops the scratch databases
println!("{}", report?);
```

Other setters: `reversibility_checks` (default true), `scratch_setup_sql`, and
`options` for a whole `VerificationOptions`. With the `embedded` feature,
`ScratchServerSource::Embedded(EmbeddedServerSettings::default())` starts a
PostgreSQL for the run instead.

## Command line

```text
DATABASE_URL=postgres://user@host/app  example-migrations <command>

releases                      release tree, possible upgrades, stranded releases
status                        current release, applied migrations, half-done migration, plan
plan    [--to RELEASE]        migrations an upgrade would run (default target: newest release)
upgrade [--to RELEASE]        apply them (use --to development for unreleased migrations)
revert  --migrations N        revert the newest N migrations
resume                        finish a half-done migration from where it stopped
abort                         undo a half-done migration
verify  --scratch-server URL | --embedded   [--crash-checks]
squash propose --release-name R4 --migration-prefix r4  --scratch-server URL | --embedded
squash accept R4  --scratch-server URL | --embedded
squash reject R4
stamp   --as RELEASE  --scratch-server URL | --embedded
dependencies [--migration ID]  what each migration needs and why; what to review by hand
release propose --release-name R3p1 --parent R3 --migrations a,b [--copy-prefix r2p2]  [server]
release accept R3p1  [--scratch-server URL | --embedded]
release reject R3p1

common options
  --lock-timeout SECONDS        commands that change the database (default 60; 0 waits indefinitely)
  --disconnect-other-sessions   terminate other client sessions instead of refusing
  --migrations-directory DIR    squash and release: where the migrations are (default: where the binary was built)
```

Commands that change the database take an advisory lock (one run per
database) and refuse while other sessions are connected
(`--disconnect-other-sessions` terminates them). After a crash, `upgrade`
refuses until you choose `resume` or `abort`. Shipped migrations are
checksummed (their SQL, ignoring CRLF and a byte order mark, and how they run:
execution modes and whether they have code): a changed released migration
blocks runs, a changed development migration only warns.

A statement that waits for a lock longer than `--lock-timeout` seconds
(default 60; 0 waits indefinitely) fails the run instead of hanging, for
example when an application reconnects during the run and holds a lock. It
limits only waiting, not how long statements run.

Commands that edit the migrations directory (`squash`, `release`) default to
the directory the binary was built from; on another machine pass
`--migrations-directory`. They refuse when the files there differ from what
the binary embeds (rebuild first), and print the directory they change.
`propose` writes a proposal completely or not at all, and `accept` is all or
nothing: if it fails halfway (a locked file, a full disk), every change is
undone and the error names the file.

## Verification without CI

`verify` builds every release from scratch on throwaway databases and runs
every possible upgrade, using either:

* `--scratch-server postgres://user@host/postgres`: an existing server (most
  accurate: same version, collations and extensions as production), or
* `--embedded`: a PostgreSQL started for the run (build with the `embedded`
  feature; `embedded-bundled` puts the binaries in the executable, or
  `--postgres-installation DIR` uses an installed PostgreSQL without download).

Scratch databases are named `migration_verify_<run id>_<n>`, where the run id
is a UUIDv7. A run removes its databases when it ends; databases left by a
killed run are dropped by the next verification against the same server once
they are more than a day old.

Use `--scratch-setup FILE.sql` for things production databases have outside
the migrations, such as `CREATE EXTENSION`. It runs in a private base
database; the server's `template1` is never changed.

Checks:

1. every release can reach the newest release;
2. every release builds from scratch; the application's `seed` runs after
   each release's migrations, so later migrations migrate real data; invariants and
   seals are checked;
3. after every migration, the **xmin guard**: a migration that writes new row versions
   in a sealed table without listing it in `tables_receiving_new_xmin` fails;
4. reverting each release's migrations restores the schema;
5. every upgrade along a line gives the target's schema; every upgrade across
   lines runs both orders from the common ancestor with the same data and
   must give the same schema and data (this catches non-commuting backports);
6. with `--crash-checks`, every phased migration is crashed after its pre phase,
   after its first batch and after its code, then resumed and aborted, and
   compared with an uninterrupted run or the state before the migration;
7. no migration file controls transactions (`BEGIN`, `COMMIT`, `ROLLBACK`,
   `SAVEPOINT`): a `COMMIT` inside a file would commit the runner's
   transaction halfway and break the crash guarantees.

Schema comparison covers schemas, tables, columns, constraints (also of
domains), indexes, views, sequences, types, domains, functions, triggers,
extensions, row security and policies; the module documentation of
`sqlx_schema::verify::schema` lists what is not compared (privileges,
comments, partition bounds, ...).

The application provides `VerificationHooks`: `seed`, `check_invariants`,
`verify_seals`, `sealed_tables` and `columns_excluded_from_data_comparison`
(columns derived from `xmin`, such as seals, differ between upgrade paths).

## Releases from selected migrations

Pick migrations for a patch release; the release gets them plus exactly
what they need, nothing more:

1. `release propose --release-name R3p1 --parent R3 --migrations dev_0007,dev_0012`
   plans the release and writes `migrations/proposals/R3p1/selection.toml`:
   every migration with why it is included (selected, or needed by another
   one: declared, or the objects it uses), and warnings to review: a
   migration that now runs before one it used to follow while both touch
   the same object, parts the analysis cannot see, and tables or columns a
   migration uses that no migration on its line creates (they exist outside
   the migrations, so the target databases may lack them).
   * When the parent is the main head (the release development builds on)
     it is a **main-line patch**: the migrations move out of development,
     which then builds on the new release with the rest.
   * Any other parent is a **backport**: the migrations and what that line
     lacks are copied as `<copy-prefix>_<n>_<name>` (reviewable and editable
     in the proposal), each linked to its original with `[[satisfies]]`.
     A copy without its own `MigrationDefinition` uses the original's.
2. Review the proposal. Optionally verify it on a database: with
   `--scratch-server URL` or `--embedded`, propose and accept build the
   resulting release tree and run every verification check on it.
3. `release accept R3p1` refuses a proposal whose migrations changed since,
   then updates `releases.toml` (and copies backport migrations into place).
   Or `release reject R3p1`.

## Release cut with squash

A squash is a proposal you review before it changes anything:

1. `squash propose --release-name R4 --migration-prefix r4 ...` merges
   consecutive single-transaction SQL-only development migrations, keeps the
   rest, and writes the result to `migrations/proposals/R4/`: the merged
   migration directories and `proposal.toml` (the replaced migrations with
   their checksums, the new release's migrations, and the verification
   result). It verifies at once that the proposal gives the same schema and
   data as the development migrations, and that its down files restore the
   base.
2. Review the proposal; edit its SQL if you like (commit it so the team can
   review it too).
3. `squash accept R4 ...` reads the proposal back, refuses it if development
   changed since `propose`, verifies it again, and only if it is equivalent
   copies the merged migrations into `migrations/`, adds `R4` to
   `releases.toml` (development moves on top of it), deletes the merged
   development migrations and the proposal. Or `squash reject R4` deletes
   the proposal.
4. Rebuild. Developer databases that ran the old development migrations:
   `stamp --as R4` compares their schema with a fresh R4 and, if identical,
   records them as R4.

`--migrations-directory` overrides where the migrations are; by default it
is the directory `embed_migrations!` read when the application was built.

## Features

| Feature | Default | What it does |
|---|---|---|
| `sql-analysis` | yes | Finds dependencies by parsing migration SQL with PostgreSQL's parser (`pg_query`). Building it needs a C compiler and libclang (on Windows: LLVM, e.g. `winget install LLVM.LLVM`). Without it (`default-features = false`) nothing is analysed and every migration is assumed to depend on all earlier ones in its line, so release selections stay safe but pull in more. |
| `embedded` | no | `--embedded`: start a PostgreSQL for verification (downloaded once to `~/.theseus`). |
| `embedded-bundled` | no | The same, with the PostgreSQL binaries built into the executable (no download). |

## Tests

```text
cargo test --workspace
```

runs everything, including the database scenarios: each one starts its own
embedded PostgreSQL 18 and stops it when it ends, so no installed server is
needed. The first run downloads the PostgreSQL binaries (about 15 MB, cached
in `~/.theseus`); later runs work offline. Another major version:

```text
SQLX_SCHEMA_TEST_POSTGRES_VERSION=14 cargo test --workspace
```

The example application's tables use `uuidv7()` (PostgreSQL 18); on older
servers the tests install a stand-in for them. The framework's own tables
do not need it.

The tests cover:

* the runner: fresh installs, the patch line R1p3 -> R3, refusing R1p3 ->
  R2, resume from a checkpoint, abort via SQL and via an undo table
  (including an interrupted abort), a simulated power loss, maintenance mode,
  the lock timeout, checksums (also through an aborted revert), revert
  (refused by an older binary), and older bookkeeping tables;
* verification of the example (with crash checks), deliberately broken
  catalogs, the schema snapshot (domains, policies, row security), squash
  proposals (accepted, edited, stale, failing halfway), and stamp;
* releases from selected migrations: main-line patches, backports with
  inherited definitions, stale proposals, rollback, and verification;
* the dependency analysis (pinned SQL cases) and the command line (exit
  codes, messages, every command);
* compile errors of `embed_migrations!` (`trybuild`).

To run them against an existing server instead (for example one with
production's version and extensions):

```text
SQLX_SCHEMA_TEST_DATABASE_URL='postgres://role:password@localhost/{database}' cargo test --workspace
```

The role only needs `LOGIN CREATEDB`; the tests never change the server's
`template1`. Test database names get a per-run suffix, so concurrent runs
against one server do not interfere. On PostgreSQL older than 18 the tests
install a `uuidv7()` stand-in in a private per-run template database
(`sqlx_schema_test_template_<run id>`, dropped by a later run after six
hours) and in the verifier's scratch base database.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option. Unless you explicitly state
otherwise, any contribution intentionally submitted for inclusion in this
work, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.
