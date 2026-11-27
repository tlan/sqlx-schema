# Design

Why the framework works the way it does, and the PostgreSQL behaviour it
relies on. Usage is in `README.md`.

## Goal

Migrations for large PostgreSQL databases (hundreds of GB, mostly on Windows
servers), run in maintenance mode, where every migration has pre SQL, optional
Rust code and post SQL for both directions; migrations can resume after a crash
or abort back to the state before them; releases form a tree with patch
branches and squashes; and the tool verifies every upgrade path itself.

## Decisions (and why)

1. **No sqlx-migrator, no sqlx built-in migrator.** Depend on sqlx 0.9 only and
   own one state table. sqlx-migrator forced two sources of truth (its table
   + our progress table), a per-migration (not per-direction) atomic flag,
   and wrapped atomic migrations in its transaction so our `begin()` became a
   SAVEPOINT (breaks `xmin` sealing). sqlx's built-in migrator is SQL-only
   (no Rust code between phases) and its `Migrator` fields are semver-exempt.
2. **Migration execution modes** (per direction):
   - `SingleTransaction`: pre + code + post in one top-level transaction.
   - `Phased { resumable, abortable }`: pre in one tx, code with its own
     transactions (batches + checkpoints), post in one tx. Each phase is
     recorded in the state table *in the same transaction as its work*.
   Phases: `pre_done`, `code_done`, `post_done`, `aborting`. Once abort has
   started, only abort may continue (resume is refused), because the abort
   code may have undone part of the work.
3. **Abort** = `MigrationCode::abort()` (batched, idempotent undo, e.g. from an undo
   table) followed by `<direction>.abort.sql`, then state flips to the
   opposite direction `post_done`. Validation: phased needs resumable or
   abortable; abortable needs abort.sql or code; abort.sql requires abortable.
4. **No snapshot/restore.** Whole-database restore is unrealistic (hundreds of
   GB, Windows; PG 18 `file_copy_method = clone` is not available on Windows
   builds). Whole-system rollback is an operations concern (VM checkpoint,
   backups), outside the library.
5. **In-place data changes**: use an undo table (old values of changed columns,
   written per batch with `ON CONFLICT DO NOTHING`, dropped in post = point of
   no return), or shadow columns + rename. Never rely on `ALTER COLUMN TYPE`
   rewrites for sealed tables.
6. **xmin facts (measured on PG 16, same on 18)**: new `xmin` on INSERT, any
   UPDATE (even same values), ON CONFLICT DO UPDATE, FK `ON UPDATE CASCADE` /
   `SET NULL` (child rows!), partition-moving UPDATE, rewriting `ALTER COLUMN
   TYPE` (int->bigint, text->varchar(5)), ADD COLUMN with volatile default or
   GENERATED STORED, SET LOGGED/UNLOGGED, copy+rename tables, dump/restore.
   Unchanged: FOR UPDATE, UPDATE matching no rows, ON CONFLICT DO NOTHING,
   ADD COLUMN (no/constant/`now()` default), DROP/RENAME COLUMN, SET NOT NULL,
   ADD CHECK, varchar widen, varchar->text, VACUUM, VACUUM FULL, VACUUM FREEZE
   (`SELECT xmin` shows the raw value), CLUSTER, REINDEX, CREATE INDEX,
   RENAME/SET SCHEMA, fillfactor, DETACH/ATTACH PARTITION.
   **Savepoints**: rows written inside a savepoint get the subtransaction id
   as xmin, while `pg_current_xact_id()` returns the top-level id. Seal from
   the row's actual xmin (`RETURNING xmin`) and write data + seal at the same
   transaction level. Migrations declare `tables_receiving_new_xmin`; verification
   fails if a sealed table gets new row versions without being declared.
7. **Release tree + migrations + satisfies** (replaces hand-written transitions),
   declared in `migrations/releases.toml`, not Rust, so tools (squash accept)
   can update it and a release cut is one reviewable diff. The macro embeds
   it and checks it against the directories; execution modes and Rust code
   stay in `MigrationDefinition`s:
   each release has a parent and adds migrations; a release's lineage = migrations on
   the path from the root. `Satisfies { applied_migration, makes_unnecessary }`
   links a backported fix to its original on another line. The plan to a
   target = target lineage minus applied/satisfied migrations, in lineage order.
   Errors: migrations not in catalog (newer release ran), migrations not on the target
   line (e.g. R1p3 -> R2 when R1p3 was released after R2: needs R2p1), out of
   order state. Exactly one `development` release (unreleased migrations); its
   parent is the *main head*. Reachability report flags releases that cannot
   reach the main head (missing forward-port), unless development carries it.
   Example tree used in tests:
   `R1 -> R1p1 -> R1p2 -> {R1p3, R2 -> R2p1 -> R3 -> development}`,
   `x1 (R1p3) satisfies x2 (R2p1)`.
8. **Dependencies between migrations**: order (ids, release order) does not
   imply dependency, so selecting migrations for a release needs the real
   graph. Edges come from `migration.toml` (`[[depends_on]]` with a required
   reason; for dependencies in Rust code or data meaning) and from static
   analysis of the SQL with PostgreSQL's own parser (`pg_query`): objects a
   migration uses or changes that an earlier one created or changed. No
   database is needed to compute the graph; building a selection on a
   scratch database is an optional extra check. Declared dependencies are
   not part of the checksum (adding a forgotten one changes no SQL).
   A missed edge is the worst outcome (a release would lack what it needs),
   so the analysis is conservative: a false dependency is preferred to a
   missed one, and what it cannot see into (`DO` blocks, function bodies,
   `CASCADE`, enum value changes, dynamic `search_path`, Rust code) is
   listed for review by hand. Data dependencies (a backfill, then
   `SET NOT NULL`) are invisible to it and must be declared. Without the
   `sql-analysis` feature (no C compiler or libclang needed) every
   migration is assumed to depend on every earlier one in its line.
9. **Squash as a reviewed proposal**: at a release cut, consecutive
   single-transaction SQL-only dev migrations merge into one migration;
   migrations with code, phased migrations and migrations linked by
   `satisfies` stay separate. `propose` writes the result to
   `migrations/proposals/<release>/` and verifies equivalence (schema +
   data); people review and may edit it; `accept` reads it back, refuses it
   when development changed, verifies again, and only then moves files and
   edits `releases.toml`. Merged migrations keep their sources' declared
   dependencies.
10. **Checksums**: SHA-256 over a migration's files and how it runs (each
   direction's execution mode, whether it has code), stored when applied.
   SQL is normalised first (no leading byte order mark, CRLF as LF), so an
   editor or a Windows checkout cannot make a migration look changed.
   Declared dependencies and `tables_receiving_new_xmin` are descriptions and
   are not included. Changed *released* migrations block runs (resume and
   abort too); changed development migrations warn. A revert that is aborted
   keeps the checksum the migration was applied with.
11. **Maintenance mode**: the runner takes an advisory lock on the admin
    database (`postgres`) keyed by the target database name, and refuses
    while other *client* sessions are connected to the target (an option
    terminates them). Autovacuum and extension background workers are not
    sessions of the application and are ignored. The lock is released
    explicitly on every error path. A `lock_timeout` (default 60 s) makes a
    statement fail instead of waiting for a lock held by a session that
    connected after the check; server-side TCP keepalives keep the idle lock
    connection alive through NATs during long runs. Forward-only between
    releases; migrations keep their own down steps (`revert --migrations N`),
    and revert refuses when the database has migrations the binary does not
    know (a newer release ran).
12. **Verification without CI** (`verify` command), against embedded
    PostgreSQL (`postgresql_embedded` 0.22, PG 13-18, Linux/macOS/Windows,
    `bundled` feature embeds binaries) or scratch databases on an existing
    server (more accurate: same version, collations, extensions):
    - build every release from scratch as a template DB, walking the tree,
      calling `seed(release)` after each release's migrations, checking
      invariants + seals, and the xmin guard after every migration;
    - reversibility: on a copy, revert migrations and compare schema to the
      snapshot taken before each migration;
    - every reachable (start, target): ancestor upgrades compare schema with
      the target template; cross-line upgrades run both orders from the
      lowest common ancestor with the same seed data and compare schema AND
      data (catches non-commuting backports);
    - optional crash checks: inject failures (after pre, after batch 1,
      after code) in every phased migration, resume / abort, compare;
    - squash equivalence; `stamp --as RELEASE` after schema comparison;
    - no migration file controls transactions (an embedded `COMMIT` would
      split a phase's work from its state record).
    Schema snapshot from the catalog (schemas, tables, columns, constraints
    including domain constraints, indexes, views, sequences, types, domains,
    functions, triggers, extensions, row security, policies; column order is
    a warning; the module lists what is not compared). Data snapshot:
    `to_jsonb(row) - excluded columns`, sorted in Rust (byte order, whatever
    the database collation). Scratch databases are named with a UUIDv7 run id,
    so verifiers on other machines can share a server; leftovers of killed
    runs older than a day are dropped by the next run, and embedded servers
    of killed runs are stopped and removed by the next start.
13. **Releases from selected migrations**: a release can take some
    development migrations plus exactly what they need (the dependency
    closure), as a reviewed proposal like squash. On the main head it is a
    main-line patch: the migrations move out of development with their ids.
    On any other parent it is a backport: the migrations, and what that line
    lacks, are copied under new ids with `[[satisfies]]` links to their
    originals, and in their run order (a selection from lines that do not
    contain each other is refused). A copy's `migration.toml` records
    `copy_of`, and only that marker makes it inherit the original's
    `MigrationDefinition`: two hand-written migrations linked by `satisfies`
    may be written differently for their lines. Reordering is reported when
    a migration moves ahead of one that stays and both touch the same
    object. Verifying the resulting tree on a database is optional.
14. **Editing the migrations directory safely**: the binary embeds the
    migrations, but squash and release edit the files on disk, so every such
    command first checks that the files (and `releases.toml`) equal what the
    binary embeds; a stale build would otherwise drop migrations it does not
    know. Proposals are built under a temporary name and renamed into place.
    `accept` logs every rename and file replacement and undoes them all if a
    step fails, naming the file. Editor and system files are ignored when
    scanning; anything else unexpected is a compile error.
15. **Three crates**: `sqlx-schema` (runtime), `sqlx-schema-macros`
    (`embed_migrations!`; procedural macros need their own crate) and
    `sqlx-schema-layout`, which parses the on-disk layout for both: the macro
    at compile time and squash/release at run time. Applications depend on
    `sqlx-schema` only.

## Code structure

* `StateTables` reads the bookkeeping tables as a whole; `DirectionState`
  is one migration's progress in one direction, and every write takes the
  connection of the transaction the work runs in.
* `Runner::builder` and `Verifier::builder` configure runs; the catalog is
  built and validated by a `CatalogBuilder`, the release tree by a
  `ReleaseTreeBuilder`, and problems are collected in `layout::Problems`, so
  every problem is reported at once.
* Errors are one `Error` enum; `Error::refused` is the "not possible in this
  state" case.

## State tables

```sql
CREATE TABLE migration_state (
    rid          uuid PRIMARY KEY,   -- uuid v7, generated in Rust
    migration_id text NOT NULL UNIQUE,
    checksum     bytea NOT NULL,
    direction    text NOT NULL,      -- up | down
    phase        text NOT NULL,      -- pre_done | code_done | post_done | aborting
    checkpoint   jsonb
);
CREATE TABLE migration_event_log (
    rid          uuid PRIMARY KEY,   -- uuid v7 generated in Rust: time of the event
    event_number bigint GENERATED ALWAYS AS IDENTITY UNIQUE,   -- order of events
    migration_id text NOT NULL,
    direction    text NOT NULL,
    event        text NOT NULL,       -- pre_done, code_done, completed, abort_started, aborted, stamped
    detail       text                 -- e.g. tables receiving new xmin
);
```

Applied = `(up, post_done)`. Half-done = phase `pre_done`, `code_done` or
`aborting`; at most one at a time. Revert order = order (by
`event_number`) of the latest `completed`/`stamped` up events.

Tables created by an earlier version without `event_number` get it on the
next run (`ADD COLUMN IF NOT EXISTS`).

The framework's tables do not use `uuidv7()`, so it runs on PostgreSQL 13+
(13 for the verifier's `DROP DATABASE ... WITH (FORCE)`; older servers are
refused). `rid` is generated in Rust (`Uuid::now_v7()`) on the machine
running the tool, so its time can be skewed between machines; ordering
therefore uses the server-assigned `event_number`, never `rid`.

## Things learned while building it

* Two autocommitted statements (insert, then write the seal) give the sealed
  row a different `xmin` than the one sealed. Verification caught this in the
  example's seed data: write data and seal in one transaction.
* Columns derived from `xmin` differ between any two upgrade paths, so they
  are excluded from data comparison and checked by `verify_seals` instead.
* Closing a connection releases its advisory lock and leaves
  `pg_stat_activity` only when the server process exits, slightly later.
  The runner unlocks explicitly and ignores its own (closing) sessions,
  identified by `application_name = sqlx-schema`, in the
  maintenance check.
* `CREATE DATABASE ... TEMPLATE` keeps `xmin` values, so template copies are
  faithful for seal checks.
* PostgreSQL has no `max(uuid)`; latest-event queries use `DISTINCT ON`.
* Autovacuum visits freshly loaded databases. A role without
  `pg_signal_backend` then cannot `DROP DATABASE ... WITH (FORCE)` (42501),
  and counting all of `pg_stat_activity` made the maintenance check refuse;
  only `backend_type = 'client backend'` counts, and drops are retried.
* In single-transaction mode the state row must exist before the code runs,
  or code saving a checkpoint fails on a fresh database.
* `read_dir` order differs between filesystems, so scanning sorts entries
  (an error message differed between Linux and Windows).
* `postgresql_embedded` with `default-features = false` has no TLS backend,
  so downloads fail; it needs `tls-rustls-ring`. Its port probe binds
  `0.0.0.0`, which makes Windows Firewall prompt for every new test binary,
  so the port is chosen on loopback. Its downloaded PostgreSQL 13 links
  `libxml2.so.2`, which newer Linux distributions no longer ship.
* On Windows, `canonicalize` returns `\\?\C:\...` paths; they are shortened
  for messages and `include_str!`. Files held open by editors or virus
  scanners make renames fail, which is why `accept` must be able to undo.
* `pg_query` (PostgreSQL's parser) needs libclang at build time, hence the
  optional `sql-analysis` feature.

## Conventions (from the user)

- Idiomatic Rust: structs, traits and `impl` blocks, not loose variables.
- Descriptive names, no abbreviations; document well.
- Avoid lifetime parameters when it can be done cleanly (use `&'static`,
  `Arc`, `Copy` types).
- Database schemas: primary key `rid`, `uuid DEFAULT uuidv7()` on PG 18, no
  `created_at` columns (time is in the uuidv7). The framework's own tables
  generate `rid` in Rust instead, so they work before PostgreSQL 18.
- No SQL functions or triggers; checks live in Rust.
