# sqlx-schema

PostgreSQL migrations as a release tree.

A Rust framework for migrating large PostgreSQL databases in maintenance
windows, with patch branches, squashed migrations, crash recovery and
built-in verification. It needs Rust 1.94 or newer, depends on sqlx 0.9
only, and supports PostgreSQL 13 and newer (the test suite runs on 13 through 18; older servers
are refused with a clear message).

| Crate | Path | Purpose |
|---|---|---|
| `sqlx-schema` | `crates/sqlx-schema` | The engine: catalog, planning, runner, verification, squash, and an optional ready-made CLI. |
| `sqlx-schema-macros` | `crates/sqlx-schema-macros` | `catalog!` and `embed_migrations!`, re-exported by `sqlx-schema` (procedural macros need their own crate). |
| `sqlx-schema-layout` | `crates/sqlx-schema-layout` | The on-disk layout (the settings file `sqlx-schema.toml`, the `rel/` and `dev/` migration folders, naming schemes, scaffolding, the project file), shared by the macros, the runtime and the command; re-exported as `sqlx_schema::layout`. |
| `sqlx-schema-cli` | `crates/sqlx-schema-cli` | The `sqlx-schema` command: `init`, `new`, `releases` and `layout` from the files alone, every other command through the project's own development binary. |
| `sqlx-schema-example` | `examples/sqlx-schema-example` | A complete example application with tests. Copy its layout. |

`DESIGN.md` explains the decisions and the measured PostgreSQL facts they
rest on (`xmin`, savepoints, multi-statement SQL).

## Concepts

**Migration**: a directory of SQL files plus optional Rust code. Its name is
its id, which never changes: `<prefix>_<description>`, where the prefix is a
number (`0004_split_name`, the default) or a UTC timestamp
`YYYYMMDDHHmmSS` (`20261129143005_split_name`), as the project's settings
choose. The prefix orders the migrations of a folder.

```text
migrations/rel/R2/0004_split_name/
  up.pre.sql        pre phase (more files: up.pre.2.sql, up.pre.3.sql, ..., each committing on its own)
  up.post.sql       post phase (optional)
  up.abort.sql      undoes up.pre when a half-done migration is aborted (optional)
  down.pre.sql      the same for the down direction (optional)
```

Anything else in a migration directory is a compile error, so a misnamed
file is never silently ignored; only editor and system files (dotfiles,
backups ending in `~`, `Thumbs.db`, `desktop.ini`) are skipped. Migration
files are stored with LF line endings (`.gitattributes`), and the checksum
ignores CRLF and a byte order mark either way.

Each direction runs in one of two modes:

* `ExecutionMode::SingleTransaction`: pre files, code and post files in one
  transaction. A failure rolls back everything.
* `ExecutionMode::Phased { resumable, abortable }`: pre files, then code with
  its own batch transactions, then post files. Each part is recorded in the
  same transaction as its work, so after a crash or power loss the migration
  can be **resumed** (the code continues from its checkpoint) or **aborted**
  (the code's `abort` step and `up.abort.sql` return to the state before the
  migration).

Numbered files of a phase commit one after another, in both modes: what
`up.pre.sql` commits is there for `up.pre.2.sql`. Use them for what
PostgreSQL only allows after a commit (a label added to an enum, then used),
or to keep finished work when a later step fails. In one transaction, the
pre files before the last and the post files after the first commit on their
own; the last pre file, the code and the first post file share one
transaction, so a migration with one file per phase is all or nothing. A run
stopped between two files is resumed with the next one (`resume`); an
abortable migration can still be aborted until a post file has committed, so
its `up.abort.sql` must cope with any number of its pre files committed.
Each file and the code start with the session's own `search_path` and role:
a `SET search_path` (or `SET ROLE`) in one file holds for that file only, as
after a resume, which starts a new session, and the runner records progress
with its own role, so a file may `SET ROLE` to one without rights on the
state tables. Use `SET LOCAL` or qualified names to make that explicit. Code
that saves or loads its own checkpoints (`save_checkpoint`,
`load_checkpoint`) does so with whatever role it set: it must keep, or
restore before checkpointing, a role that can read and write the state
tables (`RESET ROLE` before `save_checkpoint`).

A file holding only a statement PostgreSQL refuses inside a transaction
runs without one, and the runner records it right after: `CREATE [UNIQUE]
INDEX CONCURRENTLY <name> ON ...`, `DROP INDEX CONCURRENTLY`, `REINDEX
{INDEX | TABLE} [CONCURRENTLY]` (a plain one only when alone in its file, as
PostgreSQL 14+ refuses a transaction for one of a partitioned table; next to
other statements it runs in their transaction), `ALTER TABLE ... DETACH
PARTITION ... CONCURRENTLY` and `VACUUM`. So a large table gets its index
without blocking writes. Such a statement must be alone in its file (the
catalog refuses it next to others, or in an abort file), and an index built
concurrently needs a name. If the run stops there (a crash, or the build fails: a unique index
over duplicate rows), the migration is half-done; `resume` first repairs what
the interrupted statement left (it drops an invalid index, skips one already
built, finishes a pending detach, drops the `_ccnew` leftovers of a
reindex, on partitions and TOAST tables too), then runs it again. It repairs
only after a run that started the statement: the runner records the start
when the catalog shows the statement can succeed (the index name is free,
the index or partition is there), so a statement refused before it changed
anything (an index name another table already uses, a detach from the wrong
parent) fails again on resume instead of counting as done. What a repair
could not tell apart from its own leftovers is refused before the statement
runs: an invalid index of that name already on the table, invalid
`_ccnew` indexes of an earlier reindex, `REINDEX ... CONCURRENTLY` by a role
that does not own the table (PostgreSQL 17+ lets a role with `MAINTAIN`
reindex, but only the owner can drop what an interruption leaves), and,
unless the role is a superuser, `REINDEX TABLE CONCURRENTLY` of a table with
a TOAST table (the index an interruption leaves there is in `pg_toast`,
which other roles normally cannot drop from; reindex its indexes with
`REINDEX INDEX CONCURRENTLY` instead). An `abort` first brings an
interrupted pre file's statement to done or not run (as the repair does, and
it finishes a drop that left the index invalid, even one already invalid
before, since done is a state the abort file has to handle anyway), so
`up.abort.sql` sees no state in between; once a post file's statement has
started, `abort` is refused like after a committed post file (`status` says
so), and only `resume` finishes it (not after a `VACUUM` or plain `REINDEX`,
which change nothing an abort would undo). An invalid index or a pending detach left in a
database shows in its captured schema (as objects the model cannot hold),
so `schema verify` and the verifier see them. Statements that
cannot run in a transaction at all (`REINDEX SCHEMA`, `CREATE DATABASE`,
`ALTER SYSTEM`, ...) are refused, and so are names a resume could not look
up (`U&"..."`, three-part names).

**Release**: a parent release plus the migrations it adds (the folder
`migrations/rel/<release>/`). Release names are free-form (`R2`, `1.4.0`,
`2026.11`), as long as they work as folder names everywhere. A release's
lineage is the migrations of every release from the root down to it. Patch
branches are siblings in the tree, and `development` (the folder
`migrations/dev/`) holds unreleased migrations:

```text
R1 ── R1p1 ── R1p2 ─┬── R1p3
                    └── R2 ── R2p1 ── R3 ── development
```

**Dependencies**: a migration needs only the migrations it actually builds
on, not every one with a lower number. Dependencies the SQL does not show,
typically because the migration's Rust code reads what another migration
wrote, are declared in the settings file, with a reason:

```toml
[dependencies]
0005_normalize_names = [
    { on = "0004_split_name", reason = "the code reads person.first_name and last_name, which 0004 fills" },
]
```

A dependency must run earlier on the same release line; the catalog refuses
anything else. A backport copy made by `release accept` is recorded in the
settings file's `[copies]` (`<copy> = "<original>"`) and runs with the
original's code file (`EXECUTION`) unless it has its own. Dependencies visible in the SQL are found by analysing it
with PostgreSQL's own parser (`pg_query`), without a database: a migration
that uses or changes a table, column, index, type, ... depends on the
earlier migrations that created or changed it. Statements the analysis
cannot see into (`DO` blocks, function bodies, `CASCADE`, Rust code) are
listed for review by hand; `dependencies` shows the whole graph.

The analysis sees which objects migrations create and use, not what data
they leave behind: a backfill `UPDATE` followed by `ALTER COLUMN ... SET NOT
NULL` in a later migration looks independent. Declare such dependencies in
`[dependencies]`.

**Satisfies**: links a backported fix to its forward-port on another line, so
it never runs twice. In the example, `0007_lowercase_email` (released in R1p3)
satisfies `0008_lowercase_email` (R2p1), so a database at R1p3 upgrades to R3
with R2's migrations and R3's migrations but skips `0008_lowercase_email`.

The upgrade plan is the target's lineage minus the migrations already applied or
satisfied, in lineage order. The tool refuses when a database is on another
line that the target does not cover (e.g. R1p3, released after R2, cannot go
to R2; it needs R2p1), and `releases`/`verify` report releases left without a
way to the newest release (a missing forward-port).

## Getting started

```sh
cargo install sqlx-schema-cli            # the `sqlx-schema` command
cargo new --lib crates/app-schema        # a library crate for the migrations
cd crates/app-schema
sqlx-schema init --first create_person   # settings, folders, catalog, development binary, dependencies
sqlx-schema new add_phone                # migrations/dev/0002_add_phone/ (the next number, or the time)
sqlx-schema new split_name --code        # ... and src/migrations/m0003_split_name.rs
sqlx-schema release cut 1.0 --scratch-server postgres://user@localhost/postgres
                                         # verify, then dev/ becomes rel/1.0/
```

`init` adds `sqlx-schema` without TLS. To reach a database over a network,
turn on its `tls` feature (`sqlx-schema = { version = "...", features =
["tls"] }`), and on every crate that connects (see Features).

The `sqlx-schema` command:

```text
sqlx-schema init [--naming sequence|timestamp] [--first DESCRIPTION] [--name SET]
sqlx-schema new DESCRIPTION [--code]
sqlx-schema releases                     the releases and their migrations, from the files
sqlx-schema layout                       check the settings file and the folders
sqlx-schema <any other command>          run in the set's binary: release cut, squash, verify, status, upgrade, ...
options: --set NAME (a set of the project file), --crate DIR (a set's crate directory)
```

Verification needs scratch databases: `--scratch-server URL`, a server
where a role may create databases (a local development PostgreSQL will do).
`sqlx-schema releases` reads the
files; the binary's own `releases` (`cargo run --bin migrations -- releases`)
also lists the possible upgrades.

`init` and `new` work from the files alone, so they work when the crate does
not build. Every other command (`release`, `squash`, `verify`, `status`,
`upgrade`, ...) runs in the set's development binary (`cargo run --bin
migrations`, as `migrations_binary` in the settings file names it), which has
the migrations' Rust code. A project with several databases has one
migration set (crate) per database; `init` lists each in the project file
`.sqlx-schema.toml` at the workspace root, and `--set NAME` picks one.
Without `--set`, the crate you are in is used when it is a migration set,
else the project file's `default`. Files are looked for up to the repository
root (the directory with `.git`) only, `crate` paths must stay inside the
project, and on Unix a project or settings file in a directory anyone can
write to (such as `/tmp`), or writable by everyone, is refused: it could
make the command run someone else's code.

```toml
# .sqlx-schema.toml
default = "app"

[sets.app]
crate = "crates/app-schema"

[sets.audit]
crate = "crates/audit-schema"
```

## Moving from 0.2

0.3 reads a 0.2 migration set as it is, but runs some migrations
differently. Review these before upgrading databases with it:

- Numbered files (`up.pre.sql`, `up.pre.2.sql`, ...) now each commit on
  their own; in 0.2 a phase's files shared one transaction. A migration in
  one transaction that fails in its second file keeps what the first
  committed (`resume` continues with the second), and an abortable
  migration's `up.abort.sql` may run after only some of its pre files
  committed. Check the migrations with several files and the abortable
  ones, and run `verify --crash-checks`, which crashes runs after each file.
- Each file and the code start with the session's own role and
  `search_path`: a `SET ROLE` or `SET search_path` in one file no longer
  reaches the next. Repeat it in each file that needs it.
- A statement PostgreSQL refuses in a transaction (`CREATE INDEX
  CONCURRENTLY`, `VACUUM`, ...) must be alone in its file, which then runs
  without a transaction; next to other statements it is refused. Move it
  into a numbered file of its own.

## Moving from 0.1

0.2 cannot read a 0.1 migration set: `releases.toml` and freely named
migration folders are gone, and a migration id must now start with a number
or a timestamp. There is no converter. Instead the history up to the newest
release becomes one 0.2 release, and each database is stamped onto it.
`stamp` compares the database's schema with a fresh build of that release
before it changes anything.

1. With the 0.1 build, upgrade every database to the newest release, and
   finish (`resume`) or `abort` any half-done migration. All databases must
   be at that release.
2. In the migrations crate, remove `embed_migrations!`, `releases.toml`, the
   `MigrationDefinition` list and your own `catalog()`. `catalog!()`
   generates `EMBEDDED_MIGRATIONS`, `MIGRATION_DEFINITIONS`,
   `CATALOG_DEFINITION` and `catalog()`, so names of your own that clash must
   go too. Then run `sqlx-schema init`.
3. For each migration of the newest release's line, in the order it ran, run
   `sqlx-schema new <description>` (add `--code` if it has Rust code or a
   mode other than one transaction) and copy its SQL files into the new
   folder. Move its code and its `MigrationDefinition` settings (modes,
   `tables_receiving_new_xmin`) into `EXECUTION` in
   `src/migrations/m<id>.rs`. Move the dependencies from `migration.toml` to
   `[dependencies]` in `sqlx-schema.toml`. Migrations of other lines,
   including the originals of backports, are not needed.
4. `sqlx-schema release cut <name> --scratch-server <url>` verifies the
   migrations and makes them the release `<name>`.
5. For each database, run `sqlx-schema stamp --as <name> --scratch-server
   <url>` with `DATABASE_URL` set to it. A database whose
   schema differs from the fresh build is refused and left unchanged.
   Otherwise its recorded state is replaced by the release's migrations;
   the event log keeps the 0.1 history. From then on `upgrade` works as
   usual.

The state tables keep their columns. 0.2 names them `public.migration_state`
and `public.migration_event_log`. If 0.1 created them in another schema of
the search path, the commands refuse and say how to move them (`ALTER TABLE
... SET SCHEMA public`). Turn on the `tls` feature if the database is reached
over a network; 0.1 had no TLS.

## Using it in an application

Applications depend on `sqlx-schema` only. A migration set lives in a crate
(typically a library the controller and the servers share):

```text
my-schema/
  Cargo.toml
  sqlx-schema.toml        the settings and the release tree
  migrations/
    rel/R1/0001_create_person/
    rel/R2/0004_split_name/
    rel/R2/schema.json    R2's expected schema, written when it was cut
    dev/0010_add_phone/   unreleased
  src/lib.rs
```

```toml
# sqlx-schema.toml
naming = "sequence"       # or "timestamp"
migrations_binary = "migrations"  # the binary the `sqlx-schema` command runs
# released_folder = "rel" # the folder names, if you want others
# development_folder = "dev"

# [schema]                # each release's expected schema, written by `release cut`
# format = "yaml"         # default "json"
# sql = true              # also write schema.sql (the same schema as SQL), for review
# schemas = ["app"]       # compare only these schemas (default: every user schema)

# Releases in the order they were released, each with the checksum of every
# migration it added, recorded when it was cut.
[releases.R1]
[releases.R1.checksums]
0001_create_person = "75f56433…"   # 64 hex digits

[releases.R2]
parent = "R1"
[releases.R2.checksums]
0004_split_name = "4441fafa…"

[development]             # what migrations/dev/ builds on: the main head
parent = "R2"

# [dependencies]          # what the SQL does not show (see above)
# [satisfies]             # a forward-port and the fix that makes it unnecessary:
# 0008_lowercase_email = "0007_lowercase_email"
# [copies]                # backport copies and their originals (written by release accept)
# 0012_add_phone = "0010_add_phone"
# [squashed]              # what squashed and baseline migrations replaced (written by squash and retire)
# 0010_squashed = { replaced = { 0010_add_phone = "…", 0011_phone_index = "…" }, squash = "…" }
# (a record whose migration a later squash replaced too keeps its `checksum = "…"` and names that
#  squash, `squashed_into = "…"`; it goes once no record left leads on from it, e.g. after retire)
# 0001_baseline = { hash = "…" }
```

The settings file and the migrations folder may have other names or places,
set in the crate's `Cargo.toml`:

```toml
[package.metadata.sqlx-schema]
settings = "db/schema.toml"
migrations = "db/migrations"
```

Moving a migration between folders keeps its id, so a database that ran it
in development (a lab, say) is simply at the release once it is cut.
`release cut` and `release accept` record the checksums of the release they
cut. Building the catalog (at every start, and in every test that builds it)
compares them with the released migrations and refuses a migration whose
files or execution mode changed since its release, so an edited released
migration never reaches a database: not one that ran it (which would refuse
anyway), and not a fresh one (which would otherwise run the edited SQL without
complaint). Change a released migration through a new migration. A released
migration without a recorded checksum is refused too, and the error lists the
lines to add. The check runs when the catalog is built rather than at compile
time because execution modes are Rust code the macro cannot see.

```rust
// src/lib.rs
// The settings file, every migration under `migrations/` and the code files in
// src/migrations/, embedded at compile time; defines EMBEDDED_MIGRATIONS,
// MIGRATION_DEFINITIONS, CATALOG_DEFINITION and catalog(), which returns the
// catalog (built once) or its CatalogError. A misnamed SQL file, an id that does not follow the naming
// scheme, a release folder the settings file does not know, or a code file
// without its migration is a compile error. (`catalog!("db")` reads a set in
// another folder of the crate.)
sqlx_schema::catalog!();
pub mod migrations;
```

```rust
// src/migrations/mod.rs: one module per migration with Rust code, named m<id>
pub mod m0004_split_name;

// src/migrations/m0004_split_name.rs: how 0004_split_name runs, and its code.
// Migrations without a code file run in one transaction without code.
pub const EXECUTION: Execution = Execution {
    up: ExecutionMode::Phased { resumable: true, abortable: true },
    code: Some(|| Box::new(SplitName)),
    ..Execution::DEFAULT // down: SingleTransaction, tables_receiving_new_xmin: &[]
};
pub struct SplitName;
#[async_trait]
impl MigrationCode for SplitName { /* up, down, abort */ }
```

The code file is part of the migration's checksum, like its SQL: once the
migration is released, its code file must not change, not even its
formatting (keep it out of `cargo fmt` runs that touch other files, or
format it before the release). Helpers it calls from elsewhere in the crate
are not covered; keep those stable for released migrations.
(`embed_migrations!()` embeds only the migration set, for programs that list
their `MigrationDefinition`s by hand.)

```rust
// build.rs: edits of existing files trigger a rebuild on their own; this
// makes Cargo also rebuild when a migration is added.
fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
```

```rust
// src/bin/migrations.rs: the project's development and operations command line
// (see Deploying for how programs use the library and the CLI)
#[tokio::main]
async fn main() -> ExitCode {
    let catalog = match my_migrations::catalog() {
        Ok(catalog) => catalog,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    MigrationCli::new(catalog).development_commands(Arc::new(MyVerificationHooks)).run().await
}
```

Call `catalog()` in a unit test too, so an invalid catalog fails the tests
before anything ships.

Migration code is for data: conversion, cleanup and moving data between the
schema the pre files leave and the one the post files expect. Change the
schema itself (tables, columns, types, enum labels) in the SQL files, where
`verify`, the dependency analysis and squash can see it; schema changes made
from code work, but those tools cannot see them.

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

let status = runner.status().await?;                 // release, applied and half-done migrations, advice
let plan = runner.plan().await?;                     // what upgrade() would run (to the build's target release)
let outcome = runner.upgrade().await?;               // or upgrade_to("R3"); also revert(n), resume(), abort()
let down = runner.plan_downgrade_to("R2").await?;    // what downgrade_to("R2") would revert
let outcome = runner.downgrade_to("R2").await?;
let schema = runner.verify_schema().await?;          // the schema against its release's expected schema
println!("{status}\n{plan}\n{down}\n{outcome}\n{schema}");
```

The results print themselves (`Display`; a `RunOutcome` says what it did,
e.g. `reverted: ...`, from its `Operation`), so an
admin page, an HTTP endpoint or your own command line can show them without
the bundled CLI.

`downgrade_to` reverts, newest first, every applied migration that is not part
of the target release. It refuses before reverting anything when one of them
has no down files, when the database does not have all of the target's
migrations (that would be an upgrade or a move to another release line), when
a migration to revert stands in for one of the target's (a backported fix,
`satisfies`), or when one to revert ran before one that stays.

Other setters: `target_release` (the release this build expects when a command
names none; by default everything the build contains: its development
migrations when it has any, otherwise its newest release, so main and lab
builds run development and a release branch, whose `dev/` is empty, runs its
release; set it only to build an older release on purpose), `schema_check_before_upgrade` and
`schema_check_after_upgrade` (see "Schemas" below; default `SchemaCheck::NotChecked`),
and `options` to pass a whole `RunnerOptions` (it replaces
every option, so call it before the other setters). A `Runner`'s `Debug`
output never shows the password.

Errors say what to do, and applications can match on them:

- `Error::NotReady` lists the pending migrations (and the warnings);
  `Error::RunInProgress` means another process is migrating right now (the
  status shows `running:`); `Error::LockHeld` names the session holding the
  run lock.
- `PlanError::DatabaseAhead`: the database is past this build's release (use
  a newer build, or downgrade); `MigrationsNotOnTargetLine`: it is on another
  release line; `MigrationsNotInCatalog`: a newer release ran (or a squash
  or retirement replaced migrations without a record that matches; when
  the build knows none of them, `build_knows_none` is set and the message
  also suggests `stamp`, for a database another migration set made, such
  as one of sqlx-schema 0.1);
  `ReplacedWithUnrunMigrations`: the database ran migrations this build
  has only merged (squashed or retired) with others it never ran, so an
  older build must bring it up first (e.g. a lab that skipped the build
  between two squashes and never ran what the second one added; `status`
  shows the same advice, `DatabaseStatus::unknown_migrations` returns it);
  `UnknownRelease`; `OutOfOrder`: a released migration ran without an
  earlier one; `DevelopmentOutOfOrder`: an earlier development migration
  cannot run after later ones the database ran (it says why).
- `Error::HalfDone`, `NoHalfDoneMigration`, `NotResumable`, `NotAbortable`,
  `NotReversible`; `Error::MigrationFailed` names the migrations the command
  finished before the failure.
- `CatalogError` (from `MigrationCatalog::build`) lists every problem with
  the migrations, including released migrations that no longer match their
  recorded checksum.
- `Error::ChangedReleasedMigrations` (the database ran another version of a
  released migration), `UntrustedStateTables`, for stamp `SchemaDiffers`
  (with the `SchemaComparison`), and `SchemaDrift` when a schema check set
  to `SchemaCheck::Refuse` finds differences (with the `SchemaVerification`;
  after an upgrade it names the migrations that ran).
- `Error::File` names the file of an I/O error; `SourceDiffers` and
  `ChangesFailed` come from the commands that edit the migrations directory.

Warnings that did not stop a command are typed too (`Warning`), and a
`RunOutcome` knows its `Operation`. `Runner::plan_change_to` gives the
upgrade plan, or the downgrade plan when the database is past the release.

**At application startup**, before opening the connection pool, make sure the
database is at the release the build expects:

```rust
let outcome = runner.ensure_ready(StartupPolicy::Require).await?;
```

- `StartupPolicy::Require` only reads. It fails with `Error::NotReady` (listing
  the pending migrations) when the database is behind; the migrations run in a
  separate deployment step (the `upgrade` command) with the application stopped.
  This is the policy for several instances and rolling deploys.
- `StartupPolicy::Upgrade` runs the pending migrations, as `upgrade()`
  does. Maintenance mode applies, so this only works when nothing else is
  connected: one instance, called before its own pool opens.

Both fail without changing anything when this build cannot use the database:
a half-done migration, changed released migrations, migrations the build does
not know (a newer release ran, or the database is behind what this build
squashed or retired), a database past this build's release, or one
on another release line. `Require` also reports a migration run in progress
(`Error::RunInProgress`) instead of calling its half-done migration a
problem. The outcome's `warnings` report changed development migrations.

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
`options` for a whole `VerificationOptions`. In tests,
`ScratchServerSource::Embedded(EmbeddedServerSettings::default())` starts a
PostgreSQL for the run instead; it needs the `embedded` feature, which
belongs in `[dev-dependencies]` only (see Features).

## Deploying

Typically two programs care about migrations, and an operator wants a third
way in:

| Program | Does | Calls |
|---|---|---|
| The controller (starts PostgreSQL, then the servers) | migrates to the build's release before any server connects | `runner.ensure_ready(StartupPolicy::Upgrade)` |
| The server | refuses to start on a database at another release | `runner.ensure_ready(StartupPolicy::Require)` |
| Operations (in the controller, or a separate binary) | status, check, plan, upgrade, downgrade, revert, resume, abort | `Runner` methods, or the ready-made CLI |

The controller can offer the ready-made command line under its own, on the
database it already knows; it parses its own arguments any way it likes and
hands over the rest:

```rust
// `controller migrations status` -> MigrationCli gets ["controller migrations", "status"]
MigrationCli::new(catalog)
    .connect_options(options)   // --database-url and DATABASE_URL are then not offered
    .run_with_args(std::iter::once("controller migrations".to_owned()).chain(rest))
    .await
```

`MigrationCli::new` offers the operations only. `.runner_options(..)` sets
the lock timeout, the target release and the rest (`--lock-timeout` and
`--disconnect-other-sessions` override them when given; call it before
`.target_release(..)`, which it would replace). `run_with_args` prints results, returns the exit code and never
exits the process. `stamp` compares schemas only, so the operations need no
verification hooks. The example's `example-controller` and `example-server`
binaries show both roles.

A program that does not use the CLI can turn off the `cli` feature, and
`sql-analysis` (which only development needs, and which needs libclang to
build): `sqlx-schema = { version = "...", default-features = false, features
= ["tls"] }` (`tls` is not on by default; see Features). Cargo turns on a
feature for every crate of a workspace build that one of them asks for, so
give such a server its own crate, or build it on its own (`cargo build -p
server`); the example's binaries share a crate and its features.

The **development** side (`verify`, `squash`, `release`, `dependencies`) runs
in a binary of the project itself, because it needs the project's own
catalog, Rust migration code and verification hooks, and Rust has no stable
way for an already compiled program to load a library compiled later: a small
binary like the example's `example-migrations` (`src/bin/migrations.rs` above,
which `sqlx-schema init` writes). The installed `sqlx-schema` command runs it
for you (`sqlx-schema squash propose --scratch-server URL`), or run it with `cargo run`:

```sh
cargo run --bin migrations -- squash propose --scratch-server postgres://user@localhost/postgres
```

(a Cargo alias in `.cargo/config.toml`, `migrations = "run --bin migrations --"`,
makes that `cargo migrations squash propose ...`). It uses the source
directory it was built from, so it belongs on developer machines; on a
server, ship the operations.

## Command line

```text
DATABASE_URL=postgres://user@host/app  example-migrations <command>

operations (MigrationCli::new)
releases                      release tree, possible upgrades, stranded releases
status                        current release (with advice on unknown migrations), applied, half-done, plan
check   [--to RELEASE]        is the database at the release? exit 0 yes, 3 migrations pending, 4 a run in progress, 1 unusable
plan    [--to RELEASE]        migrations an upgrade (or a downgrade, to an earlier release) would run
upgrade [--to RELEASE]        apply them (default: everything this build has, development migrations included)
        [--schema-check-before off|warn|refuse] [--schema-check-after off|warn|refuse]
downgrade --to RELEASE        revert, newest first, everything not part of an earlier release
revert  --migrations N        revert the newest N migrations
resume                        finish a half-done migration from where it stopped
abort                         undo a half-done migration
stamp   --as RELEASE  --scratch-server URL
schema show [--release R | --file F] [--format json|yaml|sql] [--output F]   a schema (default: the database's)
schema verify                 the schema against its release's expected schema; exit 1 when they differ

development (.development_commands(hooks))
verify  --scratch-server URL  [--crash-checks] [--skip-reversibility-checks]
squash propose [--record hash|hash+ids|none]  --scratch-server URL
squash accept  --scratch-server URL
squash reject
dependencies [--migration ID]  what each migration needs and why; what to review by hand
release cut R4 [--squash-records hash|hash+ids|none]  --scratch-server URL
release retire --into R2 [--retire R1p3] [--record hash|hash+ids]  --scratch-server URL
release propose --release-name R3p1 --parent R3 --migrations a,b  [--scratch-server URL]
release accept R3p1  [--scratch-server URL]
release reject R3p1
adopt --from URL [--name baseline]  --scratch-server URL       a database without migrations becomes the first migration
generate --from URL --name DESCRIPTION [--rename t.old=new] [--no-renames]  --scratch-server URL

common options
  DATABASE_URL / SQLX_SCHEMA_SCRATCH_SERVER_URL   environment alternatives to --database-url / --scratch-server;
                                prefer them (or PGPASSWORD, .pgpass) for passwords: arguments show in process listings
  --lock-timeout SECONDS        commands that change the database (default 60; 0 waits indefinitely)
  --disconnect-other-sessions   terminate other client sessions instead of refusing
  --source-directory DIR        squash, release, adopt, generate: the crate holding the migration set (default: where the binary was built)
  --scratch-setup FILE          SQL run once in the base of all scratch databases (e.g. CREATE EXTENSION)
```

Commands that change the database take an advisory lock (one run per
database) and refuse while other sessions are connected
(`--disconnect-other-sessions` terminates them). After a crash, `upgrade`
refuses until you choose `resume` or `abort`. Shipped migrations are
checksummed (their SQL, ignoring CRLF and a byte order mark, and how they run:
execution modes and whether they have code): a build whose released migrations
no longer match the checksums the settings file records does not start, a database
whose stored checksum of a released migration differs blocks runs, and a
changed development migration only warns.

Maintenance mode is a check, not a barrier: sessions with the runner's own
`application_name` are ignored only when they belong to the same role and are
idle, and nothing stops an application (or its connection pool) from
connecting again after the check. To keep clients out for certain, stop them,
or close the database to them for the run (`ALTER DATABASE app ALLOW_CONNECTIONS
false` or `REVOKE CONNECT`, with the migration role exempt). Connect directly
to PostgreSQL, not through a transaction-pooling proxy such as pgbouncer: the
run lock is a session-level advisory lock, taken in the target database
(`Runner::lock_key` is its key). Any role that can connect to that database
can take the lock and so hold up migrations (`LockHeld` names who holds it);
it does not stop servers from starting on a database that is ready.

A statement that waits for a lock longer than `--lock-timeout` seconds
(default 60; 0 waits indefinitely) fails the run instead of hanging, for
example when an application reconnects during the run and holds a lock. It
limits only waiting, not how long statements run.

`check` is the command-line form of `Runner::ensure_ready(StartupPolicy::Require)`
for deployment scripts: it only reads, works while the application runs, and
tells "run `upgrade`" (exit 3) apart from a database that needs a person (exit 1:
a half-done or changed released migration, a newer release ran (or the
database is behind a squash or retirement), another release line):

```sh
example-migrations check
case $? in
    0) ;;                                  # at the release: start the new version
    3) example-migrations upgrade ;;       # with the application stopped
    4) exit 75 ;;                          # another run is migrating: try again later
    *) exit 1 ;;                           # needs a person: see the error
esac
```

Commands that edit the migration set (`squash`, `release`, `adopt`, `generate`) default to the
crate the binary was built from; on another machine pass
`--source-directory`. They refuse when the files there differ from what the
binary embeds (rebuild first), and print the directory they change.
`propose` writes a proposal completely or not at all, and `accept` is all or
nothing: if it fails halfway (a locked file, a full disk), every change is
undone and the error names the file.

## Verification without CI

`verify` builds every release from scratch on throwaway databases and runs
every possible upgrade, on an existing server:
`--scratch-server postgres://user@host/postgres`, with a role that may create
databases. The closer the server is to production (version, collations,
extensions), the more the verification proves.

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
6. with `--crash-checks`, every migration that can stop half-done is crashed
   after each numbered file, after its pre phase, after its first batch and
   after its code, and around a statement that runs outside a transaction:
   right after the run recorded its start, partway through (a second
   session holds a lock the statement waits for after its first commit, and
   the statement is cancelled while it waits) and before it is recorded;
   then resumed and aborted (as far as each is possible), and compared with
   an uninterrupted run or the state before the migration. The revert of
   every reversible migration is crashed the same way;
7. no migration file controls transactions (`BEGIN`, `COMMIT`, `ROLLBACK`,
   `SAVEPOINT`): a `COMMIT` inside a file would commit the runner's
   transaction halfway and break the crash guarantees;
8. each release's expected schema file (see "Schemas") describes what the
   release builds, and its `schema.sql` renders that file.

Schemas are compared with the schema model (`sqlx_schema::schema`): schemas,
extensions, enums, domains and their constraints, composite types,
sequences, functions and procedures, tables (columns, constraints, indexes,
triggers, replica identity, row security, policies, partitioning, storage
options) and views.
Its module documentation lists what is not compared (privileges, ownership,
comments, ...) and what it only compares by name (rules, statistics objects,
aggregates, operators, ...). A generated migration that drops an existing
view, routine or type and creates it again keeps those at run time: it saves
the object's owner, privileges (column privileges too) and comments just
before the drop and applies them to the new object right after, in both
directions.

## Schemas

`sqlx_schema::schema::DatabaseSchema` describes a database's schema, read
from the system catalog (no `pg_dump`). It compares two schemas, renders one
as SQL in dependency order, and is written as JSON or YAML with a stable
order, so a diff of the file is reviewable. Objects that belong to an
extension are left to the extension; objects the model cannot describe are
listed and never rendered. `schema show` prints a database's schema (or a
release's expected schema, or a file) as JSON, YAML or SQL.

**Expected schemas.** `release cut` writes the schema its verification built
to the release's folder (`rel/R4/schema.json`, or `schema.yaml`; with
`[schema] sql = true` also `schema.sql`, the same schema as SQL, for review),
and `catalog!()` embeds it. `[schema] schemas` limits it to some schemas. A
verified `release accept` writes one too, and `release retire` writes one
for a `--into` release cut before sqlx-schema 0.3. Releases cut before 0.3
have none. `verify` fails when a file no longer describes what its release
builds.

**Checking a database.** `schema verify` (`Runner::verify_schema`) compares
the database's schema with the expected schema of the release it is at,
without a scratch server: it shows changes made outside the migrations. It
says why it compared nothing when the database is not exactly at a release,
or the release has no expected schema. `RunnerOptions` (or
`upgrade --schema-check-before/--schema-check-after`) choose what a
difference does before an upgrade (and at `ensure_ready(Require)`) and after
it: `NotChecked` (the default), `Warn`, or `Refuse` (`Error::SchemaDrift`;
before an upgrade nothing runs). Definitions are PostgreSQL's own text,
which can differ between major versions: cut releases with a scratch server
of production's version (a note says when the versions differ).

**Adopting a database without migrations.** In a new migration set
(`sqlx-schema init`):

```sh
sqlx-schema adopt --from postgres://user@host/app --scratch-server postgres://user@host/postgres
sqlx-schema release cut R1 --scratch-server ...
sqlx-schema stamp --as R1 --scratch-server ...      # on each existing database
```

`adopt` reads the database's schema (it changes nothing there), renders it
without what an empty scratch database already has (`--scratch-setup`, the
server's template), builds the SQL on a scratch database and compares the
result with the source, and only then writes it as `dev/0001_baseline/up.pre.sql`.
Reference data is not part of a schema: add it to the file. What the model
cannot describe is listed in the file and the report, to add by hand;
`stamp` compares the schemas, so it refuses until the baseline creates them.

**Generating a migration.** Change a development database by hand (or with
another tool), then:

```sh
sqlx-schema generate --from postgres://user@host/dev_db --name add_notes --scratch-server ...
```

It builds the development migrations on a scratch database, compares their
schema with the changed database, and writes the difference as a new
development migration (`up.pre.sql` and `down.pre.sql`), after running both
on a fresh build. What is generated: new objects and columns, changed
defaults and nullability, widened `varchar`/`numeric` types, enum labels
added, removed or reordered, attributes of composite types added, dropped,
reordered or retyped, identity
and sequence options, and dropping and recreating views, functions,
constraints, indexes, triggers and policies. What is left to you (listed in
the report and at the end of the last up file): dropping tables, columns,
sequences, types, schemas and extensions; type changes that rewrite the
table or can lose data (and the views using such a column); collation,
generated-expression and partitioning changes; a column becoming or ceasing
to be an identity; data changes; objects the model cannot describe; and
a dropped function that something left to you (a table dropped by hand,
say) still uses.

The migration is numbered files that commit one after another, so it
avoids long locks and what PostgreSQL only allows after a commit:

* `up.pre.sql`: labels added to enums (PostgreSQL cannot use a label in
  the transaction that adds it);
* then the main changes;
* each new index on an existing table, built with `CREATE INDEX
  CONCURRENTLY` in a file of its own (writes go on while it builds; a
  string with a backslash is written as `E'...'`, as such a file needs);
* checks and foreign keys added to existing tables `NOT VALID` (a brief
  lock, no scan), foreign keys that need one of those new unique indexes,
  foreign keys that used a primary key, unique constraint or unique index
  the main changes drop (dropped there first, as it needs them), and a
  `CHECK (column IS NOT NULL) NOT VALID` for each column becoming
  `NOT NULL` (named `<table>_<column>_not_null_check`);
* their `VALIDATE CONSTRAINT` (a scan that does not block writes), then
  `SET NOT NULL`, which the validated check spares its scan.

Partitioned tables and partitions keep the plain statements, where
PostgreSQL does not allow these. A domain whose base type or collation
changes, or that gets a check (not `NOT VALID`) or `NOT NULL` while a stored
column holds it in a container (an array of it, a composite type or table
row type with it, before or after the migration; PostgreSQL then refuses to
change it in place), is rebuilt the way an enum is below, in that direction only
(dropping a check works in place; adding it back in the down SQL then
rebuilds). A composite type whose attributes change other than by adding
some at the end (dropped, reordered or retyped: PostgreSQL cannot change an
attribute's type while a column uses the type, and cannot reorder
attributes) is rebuilt that way too, its values converted attribute by
attribute, by name, through temporary casts (also in arrays, in domains over
it and in composite types holding it). A dropped attribute's values are
lost and a retyped one's are cast, which fails for a value that does not
convert; the report's notes name them, and the migration's code step is the
place to move or convert values that must be kept (an attribute renamed
shows as dropped and added). Views and routines the migration creates or
changes that read the type are created after the rebuild, and the down SQL
drops them before rebuilding it back. What else the migration adds cannot be
ordered around the rebuild, so a domain check or default, or a table's
default, generated expression, constraint, index, trigger or policy that
names the type itself (a `ROW(...)::type` value), or reads an attribute only
one side has from what holds the type, or that calls such a new view or
routine, leaves the type's change to you. Removing or reordering enum labels rebuilds
the type at the end of the main changes: what uses it in a way that blocks
a column's type change (on the tables with a column of the type: their
views, policies, triggers, checks, exclusion constraints and indexes; on
any table: what names the type, column defaults and policies reading those
tables; and foreign keys between its columns) is dropped, the columns move to the new type through text
(also those of tables and columns you drop by hand, which are still there), and
what was dropped is created again; what the later files add comes after the
rebuild and needs none of this. Rows holding a removed label make it fail. The down SQL does the reverse, so labels a migration adds are removed
by its down SQL the same way, and labels it removes are added back first.
Domains and composite types built on the enum (directly or through each
other) are rebuilt with it: renamed aside, created again from their
definitions, their columns moved through text. A partitioned table's column
changes on all its partitions. Functions and procedures using any of these
types or reading their tables are dropped and created again, with what uses
them (other routines, views, column defaults, checks, indexes, triggers,
policies), each after what it needs. On PostgreSQL 17 and later, generated
columns on those tables or calling such a routine have their expressions set
aside meanwhile (`SET EXPRESSION`), and one of the enum's type moves through
a temporary cast; the version is the one of the server the starting schema
is read from (for `sqlx-schema generate`, the scratch server), so use one of
production's major version (SQL written for 17 fails on 16). A partition's
own views, policies, triggers and readers count as its root table's.
A table PostgreSQL cannot change in place (a partition key using the enum,
a generated column before PostgreSQL 17 or of a domain built on it) is left
to you, unless `generate --allow-table-rewrite`
(`SchemaDiff::allow_table_rewrite`) rewrites it: the table and its
partitions are renamed aside, created again, every row is copied (through
text for the enum's columns), identity and owned sequences go on, then its
constraints, indexes, triggers, policies, foreign keys (also those
referencing it), owner, privileges and comments come back. The copy holds a
lock that blocks all access to the table until the migration's file
commits. A partition key using the enum, generated columns before
PostgreSQL 17 (or of a domain built on the enum), and a domain whose check
calls a rebuilt routine while an array or composite type holds it leave that
to you; otherwise such a check or default is dropped and added again around
the routine. Materialized views the rebuild drops come back empty and
are refreshed once all are there, each after those it reads (also through a
function); one that held no rows stays empty. `adopt` and `generate`
keep to the schemas `[schema] schemas` names. A dropped column and an added one of the same type in
the same table may be a rename (a rename keeps the data; drop and add lose
it), so `generate` asks; for scripts, `--rename person.full_name=display_name`
answers (`--rename person.full_name=` means "not renamed"), and
`--no-renames` answers every question with "not renamed". A table dropped and
one with the same columns added is asked about the same way. Review the
migration before you commit it, as you would one written by hand.

The application provides `VerificationHooks`: `seed`, `check_invariants`,
`verify_seals`, `sealed_tables` and `columns_excluded_from_data_comparison`
(columns derived from `xmin`, such as seals, differ between upgrade paths).

## Cutting a release

Planning a release is the last step on the main line, before branching for
it:

1. `release cut R4 --scratch-server URL` verifies the build
   (every release, every upgrade), then moves every migration of `dev/` into
   `rel/R4/` under the same id, writes R4's expected schema there (see
   "Schemas"), records R4 in the settings file with the checksum of each
   migration, and moves development onto R4. A failure halfway undoes
   everything.
2. Commit, rebuild, and branch for R4 from that commit. Main goes on with new
   migrations in `dev/`, on top of R4.

Nothing is renamed, so a database that ran the development migrations (a lab
setup) is at R4 afterwards, with nothing to stamp.

Development migrations of branches merged at different times may reach a
lab database out of order: it ran `0012_b`, then a branch with `0011_a` is
merged. `upgrade` runs `0011_a` late (the plan says `out of order`) when the
dependency analysis sees everything both do and `0012_b` does not depend on
it; otherwise it refuses and says why (revert `0012_b` or recreate the
database). Released migrations always run in their recorded order. A new project has no
release yet: its settings file has no `[development] parent`, development
builds on an empty database, and the first cut makes the root release.
Patches are cut on the release branch the same way (`release cut R4p1`,
whose parent is R4 there); bring its `rel/R4p1/` folder and settings entry to
main so main can upgrade databases at R4p1.

## Releases from selected migrations

Pick migrations for a patch release; the release gets them plus exactly
what they need, nothing more:

1. `release propose --release-name R3p1 --parent R3 --migrations 0017_add_fax,0022_fax_index`
   plans the release and writes `migrations/proposals/R3p1/selection.toml`:
   every migration with why it is included (selected, or needed by another
   one: declared, or the objects it uses), and warnings to review: a
   migration that now runs before one it used to follow while both touch
   the same object, parts the analysis cannot see, and tables or columns a
   migration uses that no migration on its line creates (they exist outside
   the migrations, so the target databases may lack them).
   * When the parent is the main head (the release development builds on)
     it is a **main-line patch**: the migrations move, with their ids, from
     `dev/` to `rel/R3p1/`, and development then builds on the new release
     with the rest.
   * Any other parent is a **backport**: the migrations and what that line
     lacks are copied under new ids (the next numbers, or the current time,
     with the originals' descriptions; reviewable and editable in the
     proposal), each linked to its original with `[satisfies]` and recorded
     in `[copies]`. A copy without its own `MigrationDefinition` uses the
     original's.
2. Review the proposal. Optionally verify it on a database: with
   `--scratch-server URL`, propose and accept build the
   resulting release tree and run every verification check on it.
3. `release accept R3p1` refuses a proposal whose migrations changed since,
   then moves the release's migrations into `rel/R3p1/` and records the
   release (with its checksums) in the settings file. Or `release reject R3p1`.

## Retiring end-of-life releases

When old releases reach end of life, fold their history into the oldest
release still supported:

```sh
sqlx-schema release retire --into R2 --retire R1p3 --scratch-server URL   # [--record hash|hash+ids]
```

The migrations of R2's whole lineage become one SQL baseline
(`0001_baseline`: their SQL in order, without their Rust code, which on a
fresh, empty database has no data to convert, in numbered files that commit
where the originals do, as a squash makes them, so a `CREATE INDEX
CONCURRENTLY` stays alone in its file). The SQL a squash put between code
steps, which only the merged code file holds, is in it too, in the code's
place. Verification compares it with
the full history from an empty database, schema and data, and refuses a
difference, such as reference data a migration's code writes (put that in
the baseline as SQL). Then R2 becomes the root, the releases before it go,
and so do the side lines that do not lead to R2: each must be named with
`--retire`, so no release is dropped by accident. The code files of retired
migrations and their `pub mod` lines are deleted, and so are the settings
file's entries about retired migrations (checksums, `[dependencies]`,
`[copies]`, `[satisfies]`).

Production databases at R2 or later ran exactly what the baseline replaced
(or, when they came by way of a retired side line, its fix in place of the
kept forward-port it satisfies, which is recorded by name too) and recognise
it through its record (`hash`, the default, reveals nothing;
`hash+ids` names the migrations); a record is required. A database at a
retired release is refused: upgrade it to R2 with a build from before the
retirement first.

## Squashing development migrations

A squash merges development migrations into fewer, as a proposal you review
before it changes anything:

1. `squash propose [--record hash|hash+ids|none] ...` merges consecutive
   development migrations (a merged migration takes the prefix of the first
   one it replaces: `0010_squashed`; when that one is itself a squash's
   result, the id also gets 8 hex digits of the squash's fingerprint, since
   databases may have run the old one: `0010_squashed_1f2e3d4c`), keeps the rest, and writes the result to `migrations/proposals/development/`: the
   merged migration directories and `squash.toml` (the replaced migrations
   with their checksums, the new migrations, and the verification result). It
   verifies at once that the proposal gives the same schema and data as the
   development migrations, and that its down files restore the base.
2. Review the proposal; edit its SQL if you like (commit it so the team can
   review it too).
3. `squash accept ...` reads the proposal back, refuses it if development
   changed since `propose`, verifies it again, and only if it is equivalent
   replaces the merged migrations in `dev/` and records in the settings
   file's `[squashed]` what each merged migration replaced. Or `squash
   reject` deletes the proposal.

Merging keeps the commits that matter: where an original commits between
numbered files (or between the pre and post files of a phased migration
without code), around a statement that runs outside a transaction, and after
a file that adds an enum label (the SQL after it may use the label), the
merged SQL starts a new numbered file; a merge that would put an added label
(by SQL, or by code whose file mentions the words ADD and VALUE) inside a
transaction of code running in one transaction, before more of it, is not made. Only the code file's
own text is read: a label added through a helper in another module or SQL from
`include_str!` is not seen (add labels in SQL files; code is for data). Such a merge is still caught before it is used,
because verifying the proposal runs it on an empty database, where using the
label in the transaction that added it fails. Other originals that followed one
another share a file, and so a transaction, with `RESET SESSION
AUTHORIZATION; RESET ROLE; RESET search_path;` between them, as the runner
runs before each file: a `SET ROLE` in one still holds for it only.

Migrations with code merge too. The merged migration's SQL before the first
code is its `up.pre.sql` and after the last its `up.post.sql`; between them
its code runs the originals' code and the SQL between it as steps
(`sqlx_schema::Steps`). The proposal holds its generated code file
(`code/m<id>/mod.rs`), and accepting moves the originals' code files,
unchanged, into `src/migrations/m<id>/` as its submodules. It runs in phases
when an original does: each SQL step commits on its own, each code step
batches as its original did, and the checkpoint records the step and that
step's own checkpoint, so a resume continues inside the step where it
stopped. It is not abortable. Kept apart: migrations with abort files,
phased ones that cannot resume, code not in a code file, a direction whose
code runs in one transaction next to a migration phased in that direction
(that code must keep running inside one transaction) or next to a commit
between two code steps, migrations linked by
`[satisfies]` (another release line names them), and ones declaring
`tables_receiving_new_xmin` (an `Execution` field) without code. The generated code is verified as
generated: edit it after accepting, then verify again.

The record lets databases that ran the replaced migrations (lab setups) go
on without anything by hand: such a database counts as having run the merged
migration, and the next `upgrade` records it so. `--record` chooses what is
written:

| Record | Written | Reveals | A database that ran an edited or partial set |
|---|---|---|---|
| `hash+ids` (default) | each replaced id with its checksum | the replaced ids | refused, naming what differs |
| `hash` | one fingerprint (SHA-256 over the sorted tokens of the id/checksum pairs) | nothing | refused: `stamp` or recreate |
| `none` | nothing | nothing | every such database needs `stamp --as development` |

`release cut` turns the records of the migrations it releases into the
fingerprint of each one's squash by default (`--squash-records hash`), so nothing about
development work is readable in a release; `hash+ids` keeps them, `none`
drops them. A database that ran migrations of several separate squashes is
recognised too: its unknown migrations are split into groups that match the
fingerprints (with more than 16 unknown migrations not named by a record, only
their whole set is compared).

Squashing a squash's result again keeps the earlier record: a named one gets
the checksum of the migration it produced, a `hash` one is keyed by that
migration's token (a SHA-256 of its id and checksum) instead of its id, so it
still names nothing. Recognition replays the squashes in turn, so a lab
database that ran the originals and skipped every build in between is
recognised as well as one that upgraded in between.

`--source-directory` overrides where the migration set is; by default it is
the crate `catalog!()` (or `embed_migrations!`) read when the application was built.

## Security

- **Connections**: the `tls` feature (not on by default; turn it on for a
  database reached over a network) encrypts database connections; put
  `sslmode=verify-full` (and `sslrootcert=...` for a private CA) in the
  URL in production, so a privileged migration role never talks in plain
  text or to an impostor. Pass passwords through `DATABASE_URL`,
  `SQLX_SCHEMA_SCRATCH_SERVER_URL`, `PGPASSWORD` or `.pgpass`, not on the
  command line; help output never shows them, and neither does `Debug`.
- **State tables**: `public.migration_state` and `public.migration_event_log`
  are trusted only when they belong to the migration role (or a role it
  really belongs to, or a superuser) and carry no triggers, rules or row
  security; otherwise every command refuses. Before PostgreSQL 15 any role
  may create tables in `public`, and whoever owns these tables could forge
  the state or run code with the migration role's privileges.
- **Maintenance mode** is a check, not a barrier (see Command line).
- **Embedded PostgreSQL** (tests only) keeps its data in a private (0700) temporary
  directory with a random password and listens on localhost only. Cleaning
  up after killed runs touches only directories of the same user. Its
  binaries are downloaded once into `~/.theseus` (over TLS, and checked
  against the release's SHA-256 file when it publishes one, which comes from
  the same place); pin a version (`EmbeddedServerSettings::version`, e.g.
  `=18.1.0`) or use `installation_directory` / `embedded-bundled` where that
  matters.
- **Migration SQL, migration code and `--scratch-setup`** are trusted input:
  they run with the privileges of the role that runs them. Before
  PostgreSQL 15 any role may also create functions and operators in
  `public`, which an unqualified call in migration SQL could resolve to
  (CVE-2018-1058); schema-qualify calls, or `REVOKE CREATE ON SCHEMA public
  FROM PUBLIC`.

## Features

| Feature | Default | What it does |
|---|---|---|
| `tls` | no | TLS for database connections (rustls with the Mozilla root certificates; a private CA through `sslrootcert`). Without it, `sslmode=prefer` (sqlx's default) silently connects in plain text and `sslmode=require` fails. In production use `sslmode=verify-full` in the URL, so a privileged migration role never talks to the database unencrypted or to an impostor. |
| `cli` | yes | The ready-made command line (`cli::MigrationCli`, built on clap). Programs that only call the library can leave it out. |
| `sql-analysis` | yes | Finds dependencies by parsing migration SQL with PostgreSQL's parser (`pg_query`). Building it needs a C compiler and libclang (on Windows: LLVM, e.g. `winget install LLVM.LLVM`). Without it (`default-features = false`) nothing is analysed and every migration is assumed to depend on all earlier ones in its line, so release selections stay safe but pull in more. |
| `embedded` | no | For tests only: `ScratchServerSource::Embedded` starts a throwaway PostgreSQL (downloaded once to `~/.theseus`). Enable it in `[dev-dependencies]`, never for a crate that is deployed. It also turns on TLS in sqlx for test builds, so tests pass whether or not `tls` is on; check that the deployed build has `tls`. |
| `embedded-bundled` | no | The same, with the PostgreSQL binaries built into the test executable (no download). |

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
  (including an interrupted abort), a simulated power loss, maintenance mode
  (also against a client using the runner's name), the lock timeout,
  checksums (also through an aborted revert, and the checksums
  the settings file records, which every accepted release gets), revert (refused by an older
  binary), downgrades, `ensure_ready` (pending, ahead, another line, a run in
  progress, who holds the lock), and older bookkeeping tables;
* security: state tables prepared by another role or with a rule, TLS
  support, passwords kept out of help and `Debug` output, terminal escapes
  from the state tables, and embedded-server clean-up limited to the user's
  own private directories;
* verification of the example (with crash checks), deliberately broken
  catalogs, the schema snapshot (domains, policies, row security), squash
  proposals (accepted, edited, stale, failing halfway), squash records
  (lab databases recognised by ids or fingerprint, or stamped without a
  record), and stamp;
* squashing migrations with code: the merged steps verified equivalent and
  resumed after crashes in each step, and accept undone after a failure;
* release cut (a lab database follows, the first release of a new
  project), release retire (a baseline that databases at later releases,
  also by way of a retired side line, recognise; changed files refused),
  latest as the default target and development migrations out of order;
* releases from selected migrations: main-line patches, backports with
  inherited definitions, stale proposals, rollback, and verification;
* the dependency analysis (pinned SQL cases) and the command line (exit
  codes, messages, every command), including the example controller and
  server;
* the `sqlx-schema` command (init, new, the project file, the crate you
  stand in, untrusted locations) and the layout (settings file, folders,
  naming schemes);
* compile errors of `catalog!` and `embed_migrations!` (`trybuild`).

The life of a migration set, as a team lives it, is a separate test that
`cargo test --workspace` leaves out, because it compiles a crate many times
(a few minutes on the first run):

```text
cargo test -p sqlx-schema-example --test lifecycle
```

A new crate in a scratch workspace (outside this repository, using its
crates) is set up with the real `sqlx-schema` command and compiled at every
step, and every build is kept: migrations with code, release cuts, a squash,
a feature branch built before it and merged after it, a squash of the
squash's result, and a retirement, with `hash+ids` and `hash` records. Lab
and production databases upgraded by older builds meet newer ones: labs
that ran the originals or the first squash are recognised, one that ran
only part of what the second squash merged is told to take an older build
first, production runs the merged code, a build of R1 refuses R2's
database, one at the retired R1 is refused until a build of R2 brings it
up, and the retirement leaves only the baseline's squash record.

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
