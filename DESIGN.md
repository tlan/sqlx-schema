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
   declared in files, not Rust, so tools (`release cut`, accept) can update
   them and a release cut is one reviewable diff: the settings file
   `sqlx-schema.toml` (release names, parents, checksums, satisfies, copies,
   declared dependencies, squash records) and the folders
   `migrations/rel/<release>/` and `migrations/dev/` (which migrations belong
   where; the id prefix orders a folder). The macro embeds both and checks
   them against each other; execution modes and Rust code are in each
   migration's code file (decision 18):
   each release has a parent and adds migrations; a release's lineage = migrations on
   the path from the root. `Satisfies { applied_migration, makes_unnecessary }`
   links a backported fix to its original on another line. The plan to a
   target = target lineage minus applied/satisfied migrations, in lineage order.
   Errors: migrations not in catalog (newer release ran; or, when a squash or
   baseline record shows this build merged them with migrations the database never
   ran, the database is behind and needs an older build first), migrations not on the target
   line (e.g. R1p3 -> R2 when R1p3 was released after R2: needs R2p1), out of
   order state (decision 19 allows it for independent development migrations).
   Exactly one `development` release (unreleased migrations); its parent is
   the *main head*, and before the first release it is the root. Reachability
   report flags releases that cannot reach the main head (missing
   forward-port), unless development carries it.
   Example tree used in tests:
   `R1 -> R1p1 -> R1p2 -> {R1p3, R2 -> R2p1 -> R3 -> development}`,
   `x1 (R1p3) satisfies x2 (R2p1)`.
8. **Dependencies between migrations**: order (ids, release order) does not
   imply dependency, so selecting migrations for a release needs the real
   graph. Edges come from the settings file's `[dependencies]` (each with a
   required reason; for dependencies in Rust code or data meaning) and from static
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
9. **Squash as a reviewed proposal, on development only**: consecutive
   development migrations merge into fewer, including ones with code
   (decision 20). `squash propose` writes the result to
   `migrations/proposals/development/` and verifies equivalence (schema +
   data, and that the down files restore the base); people review and may
   edit the SQL; `accept` reads it back, refuses it when development changed,
   verifies again, and only then replaces the merged migrations in `dev/`,
   records what each replaced (decision 20) and the merged migrations'
   declared dependencies (their sources', except on each other). A squash
   is never needed for a release; `release cut` (decision 17) releases
   development as it is.
10. **Checksums**: SHA-256 over a migration's files and how it runs (each
   direction's execution mode, whether it has code, and the text of its code
   file, appended only when it has one), stored when applied. The migration
   id is not covered (moving a migration between folders changes nothing).
   SQL and code are normalised first (no leading byte order mark, CRLF as
   LF), so an editor or a Windows checkout cannot make a migration look
   changed. Declared dependencies and `tables_receiving_new_xmin` are
   descriptions and are not included. Changed *released* migrations block
   runs (resume and abort too); changed development migrations warn. A
   revert that is aborted keeps the checksum the migration was applied with.
   The database's copy alone cannot protect a database that has not run the
   migration yet (a fresh install would run an edited released migration
   silently), so the settings file records every released migration's
   checksum (in `[releases.<release>.checksums]`) when the release is made
   (`release cut`, `release accept`, `release retire`), and
   `MigrationCatalog::build` refuses a released migration that no longer
   matches, or has none recorded. That is at start-up and in tests, not at
   compile time: the checksum covers execution modes, which are Rust
   constants the macro cannot evaluate. Catalogs built by hand
   (`released_checksums: None`) are not checked. Helpers that code files
   call from elsewhere in the crate are not covered.
11. **Maintenance mode**: the runner takes an advisory lock in the target
    database, keyed by its name (in one place, so every runner meets there,
    and only roles that may connect can take it), and refuses
    while other *client* sessions are connected to the target (an option
    terminates them). Autovacuum and extension background workers are not
    sessions of the application and are ignored, and so are the runner's own
    leftover sessions, recognised by `application_name` *and* same role *and*
    idle (the name alone is client-chosen, so it cannot exempt a session).
    The check is not a barrier; the README says how to close the database. The lock is released
    explicitly on every error path. A `lock_timeout` (default 60 s) makes a
    statement fail instead of waiting for a lock held by a session that
    connected after the check; server-side TCP keepalives keep the idle lock
    connection alive through NATs during long runs. Migrations keep their own
    down steps: `revert --migrations N` reverts the newest N, `downgrade --to
    R` reverts newest first everything outside R's lineage. A downgrade is
    planned completely before anything runs and refuses an irreversible
    migration, a target the database does not fully contain (that is an
    upgrade or another line), a reverted migration that stands in for one of
    the target's (`satisfies`: the target would lose the change), and a
    migration to revert that ran before one that stays (only newest-first
    reverts are known to be safe). Both refuse when the database has
    migrations the binary does not know (a newer release ran, or the database
    is behind what this build squashed or retired).
    Because of maintenance mode, migrating from application startup is the
    exception: `Runner::ensure_ready(StartupPolicy::Require)` checks (read
    only, no lock) that the database is at the build's target release and
    refuses otherwise; `StartupPolicy::Upgrade` migrates, for single-instance
    applications that call it before opening their pool. "Ready" means the
    upgrade plan to the target is empty, not that the release name matches,
    so a target with no migrations of its own (e.g. `development`) counts as
    reached.
12. **Verification without CI** (`verify` command), on scratch databases on
    an existing server (the closer to production, the more it proves: same
    version, collations, extensions). Embedded PostgreSQL
    (`postgresql_embedded` 0.22, PG 13-18, Linux/macOS/Windows) is for tests
    only: the `embedded` feature belongs in `[dev-dependencies]`, so it never
    reaches a crate that is deployed, and the command line has no option for it:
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
    lacks, are copied under new ids with `[satisfies]` links to their
    originals, and in their run order (a selection from lines that do not
    contain each other is refused). The settings file's `[copies]` records
    each copy's original, and only that marker makes it inherit the original's
    definition, i.e. its code file's `EXECUTION` (following the chain, so a backport of a backport
    runs like the first original): two hand-written migrations linked by
    `satisfies` may be written differently for their lines. Reordering is reported when
    a migration moves ahead of one that stays and both touch the same
    object. Verifying the resulting tree on a database is optional.
14. **Editing the migration set safely**: the binary embeds the
    migrations, but cut, retire, squash and release edit the files on disk, so every such
    command first checks that the files (and the settings file) equal what the
    binary embeds; a stale build would otherwise drop migrations it does not
    know. Proposals are built under a temporary name and renamed into place.
    `accept` logs every rename and file replacement and undoes them all if a
    step fails, naming the file. Editor and system files are ignored when
    scanning; anything else unexpected is a compile error.
15. **Four crates**: `sqlx-schema` (runtime), `sqlx-schema-macros`
    (`catalog!` and `embed_migrations!`; procedural macros need their own
    crate), `sqlx-schema-layout`, which reads and edits the on-disk layout
    for all of them (the macros at compile time, cut/squash/release/retire
    at run time, scaffolding for the command), and `sqlx-schema-cli`, the
    `sqlx-schema` command (decision 22). Applications depend on `sqlx-schema`
    only; the command is installed. They are released together with one
    version.
16. **The library is the interface; the CLI is optional.** Everything the
    command line does is a library call whose result prints itself
    (`Display` on the status, plans, run outcomes, release tree, routes,
    proposals, accepted releases and verification reports;
    `DependencyGraph::describe`), so applications
    build their own admin interface, or none. The ready-made
    CLI (`cli` feature, clap) is configured by the program
    (`MigrationCli::new(catalog).connect_options(..)`), runs on any argument
    list (so a controller can nest it under its own command, parsed however
    it likes) and never exits the process. It offers the operations by
    default; `development_commands(hooks)` adds verify/squash/release/
    dependencies, which need the source directory, scratch databases and the
    project's compiled-in code and hooks, so they live in a binary of the
    project; the installed `sqlx-schema` command runs that binary for them
    (decision 22).
17. **The layout: one settings file, folders, stable ids.** A migration set
    is a library crate (the controller and servers share it); everything the
    build needs is inside it, so it builds on its own (vendored or
    published):
    ```text
    my-project/
      .sqlx-schema.toml               tools only: the migration sets and the default
      crates/app-schema/
        Cargo.toml                    [package.metadata.sqlx-schema] renames, if any
        sqlx-schema.toml              the one settings file of this set
        migrations/rel/R1/0001_create_person/, rel/R2/..., dev/0010_add_phone/
        src/lib.rs                    sqlx_schema::catalog!();
        src/migrations/m0004_split_name.rs   execution and code of that migration
        src/bin/migrations.rs         the development binary
    ```
    Folders give membership; nothing lists migrations, so adding one is a
    new directory, and migration directories hold only SQL (no per-release or
    per-migration TOML). Ids are `<prefix>_<description>`, the prefix a
    number (`sequence`, 4+ digits) or `YYYYMMDDHHmmSS` (`timestamp`, UTC, so
    two people on one day do not collide), as the settings choose; the build
    refuses ids not following the scheme, two equal prefixes in a folder and
    one id in two folders. **Ids never change**: `release cut R4` (the last
    step on main before branching for R4) moves `dev/` into `rel/R4/` under
    the same ids and records R4 with its checksums, so a lab database that
    ran development is at R4 afterwards. Release names are free-form (`R4`,
    `1.4.0`, `2026.11`) but must be portable folder names (no Windows-
    forbidden characters, `.`, `..`, trailing dot or space, device names,
    names differing only in case, or `development`); nothing sorts them or
    reads meaning into them. The settings file and migrations folder may be
    renamed in the crate's `Cargo.toml`; folder names and naming are in the
    settings file. One database holds one migration line. Patches are cut on
    the release branch (`R4p1`) and their folder brought to main.
18. **Code files and `catalog!`.** A migration's Rust code is
    `src/migrations/m<id>.rs` (`m` because a module name cannot start with a
    digit), declared in `mod.rs` like any module, so IDEs, `cargo check` and
    clippy see it; it holds `pub const EXECUTION: Execution` (modes, code,
    `tables_receiving_new_xmin`) and does not move at a release cut.
    `catalog!()` pairs code files with migrations by name (a code file
    without its migration, or one not declared, is a compile error) and
    generates `EMBEDDED_MIGRATIONS`, `MIGRATION_DEFINITIONS`,
    `CATALOG_DEFINITION` and `catalog()`, which returns the catalog or its
    `CatalogError` (no panic). A code folder `m<id>/` (a merged migration)
    is checksummed as all its `.rs` files.
19. **Latest by default; development out of order.** A runner without
    `target_release` targets everything the build contains (development when
    it has migrations, else the main head): main and lab builds run
    development, a release branch (empty `dev/`) runs its release. Safe
    because ids never change. When a database misses a development
    migration that sorts before ones it ran (a branch merged later), it runs
    late (`UpgradePlan::run_out_of_order`) only when no later applied
    development migration depends on it and the analysis sees everything
    both do; otherwise `DevelopmentOutOfOrder` explains. Released migrations
    always run in their recorded order. The graph is built only when a plan
    meets the case.
20. **Squash records and recognition; merged code.** What a squash replaced
    is recorded in `[squashed]` as the replaced ids with their checksums and
    the squash's fingerprint (`hash+ids`), one fingerprint (`hash`: SHA-256
    over the sorted, length-prefixed id/checksum pairs; reveals no names,
    SQL or count) or nothing (`none`: such databases need `stamp`). The
    runner treats a database's unknown applied migrations as the squashed
    migration when they match a record. The squash history is replayed:
    a named record whose migrations are all there turns them into its
    migration, a set whose fingerprint is a `hash` record's (the whole set,
    or for up to 16 migrations any subset) into that squash's migrations,
    until nothing changes; an edited or partial set is not matched. A squash
    of a squash's result keeps the earlier record (named: with the checksum
    of the migration it produced; `hash`: keyed by that migration's token,
    SHA-256 of its id and checksum, so it names nothing), so a database
    that skipped every build between the squashes is followed through both.
    A kept record names the later squash's fingerprint (`squashed_into`).
    When no record left takes what it produces, as the replay would (a
    named record listing its migration, or a `hash` record of that squash,
    which turns the set into every migration of the squash), it leads
    nowhere (retired into a baseline, or squashed again with nothing
    recorded), and `squash accept`, `release cut` and `release retire` drop
    it when they write the settings file.
    The fingerprint is SHA-256 over the sorted tokens, which lets a `hash`
    record stand for a migration it does not name. A re-squash's merged id
    gets 8 hex digits of its fingerprint (`0010_squashed_1f2e3d4c`): the
    plain id is taken, and databases may have run its old version.
    Matching only reads; the next change records the squashed migration in
    their place in one transaction (`recognised` event), and it keeps the
    completion position of the last migration it replaced, so reverts and
    downgrades keep their order. `release cut` turns named records into each
    squash's fingerprint by default. Migrations with code merge as
    [`Steps`]: the SQL before the first code is `up.pre.sql`, after the last
    `up.post.sql`, and between them the originals' code (moved unchanged into
    `src/migrations/m<id>/` as submodules of a generated `mod.rs`) and the SQL
    between it. Phased when an original is: SQL steps commit on their own,
    code steps batch as before, and the checkpoint is `{"step": n,
    "checkpoint": ...}` per level (`MigrationContext::for_step`, nested for a
    merged migration merged again), so a resume continues inside the step.
    Merged code is resumable, not abortable; abort files, non-resumable
    phases, code outside a code file, a direction whose code runs in one
    transaction next to one phased in that direction, `satisfies` links and
    `tables_receiving_new_xmin` without code keep a migration out. A
    proposal is verified before its generated code compiles: the steps are
    registered for the merged migration at run time.
21. **Retiring end-of-life releases** is the only squash of released history:
    `release retire --into R2` folds R2's lineage into one SQL baseline
    (`<first prefix>_baseline`; a fresh database is empty, so
    data-converting code has nothing to do), verified against the full
    history from an empty database (schema and data; reference data written
    by code shows as a difference). R2 becomes the root; the releases before
    it go, and side lines that do not lead to R2 must be named (`--retire`).
    Retired migrations' code files, settings entries and `satisfies` links
    go. A record is required (`hash` or `hash+ids`), so databases at R2 or
    later recognise the baseline; a kept forward-port is recorded as
    standing for a retired side line's fix, for databases that came that
    way. The plan is made again before applying, so files changed during
    the verification are refused.
22. **The `sqlx-schema` command** works from the files, so it works when the
    crate does not build: `init` (settings, folders, catalog, development
    binary, `build.rs`, dependencies, the project file entry), `new` (the
    next id, optionally the code file), `releases`, `layout`. Every other
    command runs in the set's binary (`cargo run --bin=<migrations_binary>`,
    a validated name), which has the Rust code. The project file
    `.sqlx-schema.toml` lists a project's sets for the command only (the
    macros never read it). Without `--set`, the crate you stand in comes
    first; files are looked for up to the repository root only, `crate`
    paths must stay inside the project, and files in world-writable
    directories or writable by everyone are refused, so a planted file
    cannot make the command run another user's code. Production keeps using
    the controller binary, which embeds everything.

## Code structure

* `StateTables` reads the bookkeeping tables as a whole; `DirectionState`
  is one migration's progress in one direction, and every write takes the
  connection of the transaction the work runs in.
* `Runner::builder` and `Verifier::builder` configure runs; the catalog is
  built and validated by a `CatalogBuilder`, the release tree by a
  `ReleaseTreeBuilder`, and problems are collected in `layout::Problems`, so
  every problem is reported at once.
* Errors are one `Error` enum (`#[non_exhaustive]`, like the other public
  enums and result structs); `Error::refused` is the "not possible in this
  state" case, `Error::File` an I/O error naming its path (`.at(path)`).
* Internals that bypass the runner's checks (`MigrationExecutor`,
  `DirectionState`, the state-table writes) are crate-private.
* `Runner::in_maintenance_session` wraps every command that changes the
  database; the verifier's checks record into a `VerificationRun`.
* Squash and selection proposals share `proposal_file` (`ProposalLocation`,
  `ProposalReader`, `write_files`), `FileChanges::apply_all_or_nothing` and
  the `leak` module.

## State tables

Both live in `public` and every statement names them so (never through the
`search_path`). `StateTables::check_trusted` refuses them, before migrating
and when reading the status, unless they belong to the migration role (or a
role it really belongs to, or a superuser) and carry no triggers, rules or
row security: before PostgreSQL 15 any role could create them first.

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
* From the security audit: sqlx without a `tls-*` feature silently connects
  in plain text under the default `sslmode=prefer` (and `postgresql_embedded`
  turns rustls on for sqlx in test builds, which hides it); clap prints
  environment values in `--help` unless told not to; sqlx's
  `PgConnectOptions` `Debug` includes the password; a process substitution's
  failure does not trip `set -e`; scanning the shared `/tmp` and running a
  path found there runs another user's program; any role could prepare the
  state tables in `public` before PostgreSQL 15; `application_name` is
  chosen by the client and proves nothing.
* A test that needs a session connected *after* the maintenance check has to
  wait (from another database, e.g. `postgres`) until the run has its own
  connection; anything connected to the target before that makes the check
  refuse.

## Conventions (from the user)

- Idiomatic Rust: structs, traits and `impl` blocks, not loose variables.
- Descriptive names, no abbreviations; document well.
- Avoid lifetime parameters when it can be done cleanly (use `&'static`,
  `Arc`, `Copy` types).
- Database schemas: primary key `rid`, `uuid DEFAULT uuidv7()` on PG 18, no
  `created_at` columns (time is in the uuidv7). The framework's own tables
  generate `rid` in Rust instead, so they work before PostgreSQL 18.
- No SQL functions or triggers; checks live in Rust.
