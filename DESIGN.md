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
   - `Phased { resumable, abortable }`: pre, then code with its own
     transactions (batches + checkpoints), then post. Each part is
     recorded in the state table *in the same transaction as its work*.
   Numbered files of a phase (`up.pre.sql`, `up.pre.2.sql`, ...) exist to
   commit one after another, in both modes: what a file commits is there
   for the next (an enum label added and then used, which PostgreSQL
   refuses in one transaction; work split so a crash keeps what finished).
   In one transaction, the pre files before the last and the post files
   after the first commit on their own, and the last pre file, the code and
   the first post file share a transaction, so one file per phase is still
   all or nothing. Phases: `pre_file_<n>` (the first n pre files
   committed), `pre_done`, `code_done`, `post_file_<n>`, `post_done`,
   `aborting`. A stop between files always resumes with the next file
   (nothing is half-done); a stop while code may be half-done resumes only
   when resumable. Abort undoes the pre phase and the code, so it is
   refused once a post file committed, and `abort.sql` must cope with any
   number of pre files committed. Once abort has
   started, only abort may continue (resume is refused), because the abort
   code may have undone part of the work. (Until 0.3 every phase's files
   shared one transaction, which made several files no more than one.)
   A file holding only a statement PostgreSQL refuses in a transaction
   (`CREATE`/`DROP INDEX CONCURRENTLY`, `REINDEX {INDEX|TABLE}
   [CONCURRENTLY]` (plain only alone in its file: on 14+ PostgreSQL refuses
   a transaction for a partitioned relation, which the text does not show,
   and a plain one of anything else runs the same without one), `DETACH
   PARTITION ... CONCURRENTLY`, `VACUUM`; recognised by a small tokenizer, `sql_text.rs`, since `pg_query` is optional) runs
   without one and is recorded in the next transaction. The gap between
   cannot be closed, so a resume repairs instead: what each statement leaves
   when interrupted is known (an invalid index, a `_ccnew` index, a pending
   detach) and is checked first, by name; hence an unnamed concurrent index
   is refused. The repair runs only when the run logged `file_started` for
   that file, which it does only when the catalog shows the statement can
   succeed (the index name free, the partition attached): otherwise a
   statement that failed before changing anything ("already exists", the
   wrong parent) would look like an interrupted one and be recorded as done.
   What the repair could not tell apart from its own leftovers (an invalid
   index of that name on the table, `_ccnew` leftovers of an earlier
   reindex), or could not drop (any leftover of a reindex by a role that
   does not own the table, which PostgreSQL 17+ allows with `MAINTAIN`; a
   TOAST table's leftover of `REINDEX TABLE CONCURRENTLY`, in `pg_toast`,
   for a role that is not a superuser: stricter than needed for one granted
   USAGE there, but never stuck) is refused before the statement runs. Abort first brings an
   interrupted pre file's statement to done or not run (the repair, plus
   finishing a drop that left the index invalid; an index already invalid
   before the run cannot be told apart, and is dropped as the statement
   would, which is right either way: the drop may have finished before the
   crash, so the abort file handles done), as the abort file cannot know
   the states between; after a post file's statement started, abort
   is refused (it never undoes post files; a `VACUUM` or plain `REINDEX`
   aside) and `status` reports it, as the
   phase alone does not show it. The schema model lists invalid indexes and
   pending detaches as unsupported objects, since an invalid index's
   definition is that of a built one. Every file and the code
   start with `RESET SESSION AUTHORIZATION; RESET ROLE; RESET search_path`
   (the runner's own `lock_timeout` and keepalives stay): a session `SET`
   in an earlier file would reach the next only on a first run, never after
   a resume, and would leak into the migrations after it. The same reset
   runs, in the same transaction, before every state write that follows a
   file or code (and an abort's, and a merged migration's step record), and
   before each original's code among a merged migration's steps, so the
   state tables the runner writes are written by the session's own role,
   never by one a file switched to (`SET ROLE app_owner` for its objects'
   owner), which may have no rights on them. The checkpoints code saves and
   loads itself (`MigrationContext::save_checkpoint`/`load_checkpoint`) are
   the exception: they run in the code's transaction, with whatever role the
   code set, and resetting there would undo that role in the middle of
   its batch. Code that switches role and checkpoints must keep a role that
   can read and write the state tables, or restore one (`RESET ROLE`) before
   it checkpoints.
   The tokenizer follows PostgreSQL's lexer where it matters for this (line
   comments end at `\r` too, non-ASCII identifier and dollar-tag
   characters, ASCII-only case folding, 63-byte truncation) and refuses what
   it cannot read for sure (`U&"..."` names, a `'...'` string with a
   backslash, whose meaning depends on `standard_conforming_strings`). A first pre file of that kind writes `pre_file_0` before it
   runs, so even a failure there leaves a half-done direction to resume.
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
    - optional crash checks: inject failures (after each numbered file,
      after pre, after batch 1, after code; around a statement outside a
      transaction: after its `file_started`, partway, before it is
      recorded) in every migration that can stop half-done, both
      directions, resume / abort, compare. "Partway" holds a `ROW
      EXCLUSIVE` lock on the statement's table from a second session,
      which every concurrent statement waits for after its first commit,
      and cancels the statement once `pg_blocking_pids` shows it waiting;
      `DETACH ... CONCURRENTLY` also adds the partition constraint as a
      `CHECK`, which an abort or a re-attach must drop;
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
    Merging keeps the commits that matter: between numbered files, between
    a phased migration's pre and post files without code, around a
    statement that runs outside a transaction and after a file adding an
    enum label (the only cross-migration commit PostgreSQL requires: a
    label cannot be used in the transaction that added it; detected by the
    words ADD and VALUE anywhere in the file, even apart, so comments
    between them, DO blocks and concatenated EXECUTE strings count), merged SQL starts a new
    numbered file (or, between code steps, a new step); other consecutive
    originals share a transaction (the user's choice: only the commits
    PostgreSQL requires), separated by the runner's session reset (one
    constant, `executor::RESET_SESSION`), so a `SET ROLE` reaches no other
    original's SQL; the dependency analysis takes `RESET search_path` for
    the search path a file starts with; a merge whose code runs in one transaction is not
    made where an added label would sit in that transaction before more of
    it (code counts as adding one when its code file's text has both words,
    or when that text is not known; a helper module or `include_str!` SQL
    is not seen, a documented limit: the proposal's verification on an empty
    database fails on such a label used too early, so it is refused, never
    run on a real database); a
    merge whose code runs in one transaction is not made where a commit
    would fall between its code steps. Merged code is resumable, not abortable; abort files, non-resumable
    phases, code outside a code file, a direction whose code runs in one
    transaction next to one phased in that direction, `satisfies` links and
    `tables_receiving_new_xmin` without code keep a migration out. A
    proposal is verified before its generated code compiles: the steps are
    registered for the merged migration at run time.
21. **Retiring end-of-life releases** is the only squash of released history:
    `release retire --into R2` folds R2's lineage into one SQL baseline
    (`<first prefix>_baseline`; a fresh database is empty, so
    data-converting code has nothing to do; the SQL between the steps of a
    squash's merged code, which only its code file holds, is read from the
    built `Steps` through `MigrationCode::merged_steps` and comes in the
    code's place, nested merges included), its SQL split into numbered
    files where the originals commit, as a squash splits it (a statement
    outside a transaction alone, a commit after an added enum label), verified against the full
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

### Reading, verifying and generating schemas

Built in 0.3. One building block (23) serves three uses: verifying a
database's schema (24, 25), adopting a database that has no migrations (26)
and generating migrations (27).

23. **A schema model** (`sqlx_schema::schema::DatabaseSchema`, replacing
    `SchemaSnapshot`'s definition strings). It is read from the system
    catalog, in one transaction with `search_path` set to `pg_catalog`, so
    every definition PostgreSQL prints names user objects with their schema
    and rendered SQL means the same whatever path it runs with. No
    `pg_dump`: it needs a binary matching the server, and its output has
    `SET`s, ownership and psql commands that migration files must not
    contain. PostgreSQL 13+. Objects that belong to an extension are left
    to it, and the state tables are never part of it. Each type, sequence,
    function, table and view keeps its dependencies (`pg_depend`'s normal
    ones, with rewrite rules, column defaults, row types and array types
    mapped to the object they belong to, and a table's constraints named
    `constraint schema.table.name`: what a view grouping by a primary key
    or an `ON CONFLICT` in a `BEGIN ATOMIC` body needs), so SQL is rendered in dependency
    order: extensions after those they require; types, sequences,
    functions, tables (with their constraints other than foreign keys,
    which a view grouping by a primary key or a `BEGIN ATOMIC` body using
    `ON CONFLICT` needs) and views by their dependencies; then sequence
    owners, indexes, replica identities (of tables and materialized
    views), foreign keys, triggers (and how
    they fire), row security and policies,
    which only need what comes before. A function whose `BEGIN ATOMIC`
    body reads a table, called by that table's column default or check (or
    by the default or a check of a domain the table uses), makes a cycle:
    as `pg_dump` does, the table or domain is created without the defaults
    and constraints closing it (their needs are kept apart for this; a
    domain default's are recorded as the domain's own, and are those other
    than its base type and collation), which are added once the function
    exists. Only when the table or domain then needs nothing still missing
    (its own needs, from column types and a partition key, are kept apart
    too): a partition key or generated column calling the function cannot
    be added later (a column added later would change the column order).
    There a function of the cycle is created first as a placeholder: its
    `pg_get_functiondef` header (name, parameters, result), `LANGUAGE
    plpgsql IMMUTABLE` and a body returning a fixed value of its result
    type (PL/pgSQL is never inlined, so a partition key calling it is no
    constant expression). PostgreSQL evaluates an immutable call with
    constant arguments while creating the table, so the value is not null
    where one is known: `1` for numbers and `'1'` for text (rather than
    zero or empty: a key dividing by it, or casting it, still builds),
    `false`, `'epoch'`, `'{}'` for arrays and multiranges, `'empty'` for
    ranges, `'null'` for JSON, an enum's first label, a domain's base
    type's value when the domain has no checks. With null, `x + f()` in a
    partition key would fold into a constant, which PostgreSQL refuses. The
    function chosen is preferably one a table of the cycle calls itself, so
    what PostgreSQL evaluates is the placeholder's own value, not what a
    real function makes of another's (`(f())[1]` of `'{}'` is null). For
    another result type the placeholder returns null, and when the schema
    has a partitioned table the cycle stays refused. No value suits every
    expression (`1 / (f() - 1)` fails for `1`; the original schema was
    built with some value its author chose), so a key or generated column
    whose constant part fails for the placeholder's value makes the
    rendered SQL fail, which building it on a scratch database reports.
    A bare `RETURN` where
    the result is void, a set or `OUT` parameters. Its real definition
    replaces it with `CREATE OR REPLACE`
    once the table exists. `pg_dump` (14-18) cannot restore such a schema:
    it writes the table before the function, or the generated column as a
    default. A generated migration's down SQL puts the placeholder back
    before dropping the table (the real body would hold on to it), then
    drops the function. Only a cycle no placeholder breaks either (the
    function's own signature names what is missing) is refused
    (`DependencyCycle`, naming its objects) by rendering, `adopt` and
    `generate` (when all its objects are new) instead of producing SQL
    that fails. Materialized views are created
    `WITH NO DATA` and refreshed at the end, as `pg_dump` does (a function
    their query calls may read a view created later, and a function body
    leaves no dependency), each after the materialized views it may read:
    those it reaches through the views and functions it depends on and,
    as a function body leaves no dependency, any view, materialized view
    or function whose name a function it reaches mentions as a word (a
    false need only reorders; a cycle keeps creation order). One that is
    not populated stays so: when a populated one reads it, it is filled
    before that one and emptied again (`WITH NO DATA`) at the end. Whether a
    materialized view holds rows is data, not schema (an application
    refreshes it): it is captured and rendering reproduces it, but it is
    not compared, so a refreshed database shows no drift and `generate`
    writes no `REFRESH` for it. Domain constraints that are
    `NOT VALID` are added after `CREATE DOMAIN`. Function bodies are not checked while the SQL runs
    (`check_function_bodies`), as `pg_dump` does. The model is compared
    through keys and definitions (`objects()`), written to and read from
    JSON and YAML (`serde_norway`, the maintained fork of `serde_yaml`) with
    a stable order, and diffed (27). An object it sees but cannot describe
    (rules, statistics, aggregates and window functions, operators,
    operator classes and families, collations, conversions, range and base
    types, text search objects, casts, foreign data wrappers, foreign tables
    and servers, publications, event triggers, table inheritance, typed
    tables, other table access methods, unlogged sequences of their own, a
    partition's own column settings and trigger firing, NOT NULL constraints that are NOT
    VALID or NO INHERIT, invalid indexes and pending partition detaches) is
    listed in
    `unsupported` with its schema (none for database-wide objects), compared
    by name and never rendered; commands that would render it list it as work
    left to a person. `without(base)` leaves out what an empty database
    already has (a scratch setup, the server's template), which SQL must not
    create again. Keys quote names where SQL needs it (`public."a.b"`), so
    two objects never share one. The capture reads one snapshot
    (`REPEATABLE READ`) unless the caller's transaction already decides.
    SQL the model writes is never trusted unchecked: it is built on a
    scratch database and compared with its source.
24. **Every release's expected schema.** `release cut` writes the schema its
    verification built (`VerificationReport::built_schema`) to the release's
    folder, a verified `release accept` likewise, and `release retire` for
    an `--into` release that has none. The settings file's `[schema]`
    chooses JSON (default) or YAML, `sql = true` adds `schema.sql` (the same
    schema rendered, for review), and `schemas = [...]` limits it; the
    limit is recorded in the file (`scope`), so whoever compares with it
    limits the database the same way. The file the runtime reads is JSON or
    YAML: reading SQL back needs a database, and interpreting DDL without
    PostgreSQL would be guessing. `catalog!()` embeds the files
    (`ReleaseDefinition::with_expected_schema`), so a production check needs
    no scratch server. `verify` fails when a file does not describe what
    its release builds, or `schema.sql` does not render it; a file written
    on another PostgreSQL major version only warns, since definitions can
    print differently. Development has none; releases cut before 0.3 have
    none, and checks say so instead of failing.
25. **Verifying a database's schema** against its release's expected
    schema: `Runner::verify_schema` and the `schema verify` command (exit 1
    on a difference). `RunnerOptions::schema_check_before_upgrade` (also
    applied by `ensure_ready(Require)` when the database is ready) and
    `schema_check_after_upgrade` choose what a difference does:
    `SchemaCheck::NotChecked` (the default, so existing applications behave
    as before), `Warn` (a `Warning::Schema`), or `Refuse`
    (`Error::SchemaDrift`; before an upgrade nothing runs, after one the
    error names what ran). A check that cannot run (the database is between
    releases, the release has no expected schema) is a warning when a
    check was asked for. The state tables are never compared; column order
    stays a warning.
26. **Adopting a database without migrations** (`adoption::SchemaAdoption`,
    the `adopt` command). Only into a migration set without migrations. It
    reads the database the user names (changing nothing), limited to the
    `[schema] schemas` the set manages, renders it without what an empty
    scratch database has, builds the SQL on a
    scratch database and compares the result with the source, and only
    then writes `dev/<id>_baseline/up.pre.sql` (no down file, as for a
    retired baseline). Unsupported objects are listed at the top of the
    file and in the report. Reference data is not included. `release cut`
    then builds it from scratch and records it with its expected schema,
    and `stamp` records each existing database onto it after comparing
    schemas, so a rendering mistake or a missing object is caught before
    anything is recorded.
27. **Generating migrations** (`schema::SchemaDiff`,
    `generation::MigrationGeneration`, the `generate` command). The desired
    schema comes from a database the user names. It is diffed with what
    the development migrations build on a scratch server (both limited to
    `[schema] schemas`, without what an empty scratch database has), and
    the result is written as a new development migration (up and down). Each change is a
    step with its up SQL and the down SQL undoing it, in phases (renames;
    drops of policies, triggers, views (with functions reading them),
    foreign keys, constraints, indexes; new schemas and extensions; types, sequences, functions
    and tables in dependency order; column changes; constraints; views (a
    view grouping by a primary key needs it) together with what names a
    column or attribute added to an existing table or composite type it
    depends on (a `BEGIN ATOMIC` body reading a new column, created or
    replaced) and what needs one of them (a `BEGIN ATOMIC` body reading a
    view, a table whose default calls such a function), with the changes
    of existing tables, domains and composite types that name one of
    those (a default, check or column calling such a function, a column
    of such a domain) or a column such a change adds, in dependency
    order (so the down SQL undoes each before what it needs), the down SQL
    dropping a function replaced there before what the replacement needs
    is dropped (it is recreated as it was once the renames are undone)
    or, when something uses it, restoring it with the renames applied,
    column renames included (left to a person when a parameter or another
    relation it reads may have a column of the old name); sequence owners; indexes,
    foreign keys, triggers, row security, policies; materialized views
    created or recreated here, created `WITH NO DATA` and filled in the
    order rendering uses (23; one reading a materialized view that holds
    no rows in the database and is not created here is left empty, with a
    note, as filling it would fail);
    dropped functions last, once no default or domain uses them; one that
    something left to a person still uses, such as a table, column or
    domain dropped by hand, is left too, as dropping that object's trigger,
    default, check, index or policy would change it until it goes). The down
    SQL undoes the new state backwards, then the renames, then recreates
    what was dropped and the functions it replaced as they were before the
    renames (from the original schema, not the renamed model: a `BEGIN
    ATOMIC` body PostgreSQL kept in step with a rename names the old table
    again only once it is renamed back). A table rename is applied to the
    bodies of functions that depend on the table (only SQL-standard bodies
    do), so such a function does not look changed. A new column whose
    default calls a function reading that column (one the migration
    creates or replaces: an unchanged body cannot read a column that is
    new) is added without the default, which is set once the function
    exists (the down SQL drops the default first; rows the table has get
    NULL, which a note says); a new table or
    domain whose default or check closes such a cycle gets those parts
    added later as rendering does (23). Views are dropped and recreated when
    they or what they depend on change (a column type) or a constraint
    they depend on is dropped (a primary key a view groups by, renamed),
    with everything that depends on them, functions with a `BEGIN ATOMIC`
    body included (one that a default, check or domain uses is left to a
    person) and the policies of a table reading them in a subquery (as
    they are, on a table dropped by hand; no other part of a table can
    read a view), and a table's policies and triggers when one of
    its columns changes type (PostgreSQL refuses while they use it). Views
    on a column whose type change is left to a person are left too (listed),
    since PostgreSQL refuses the change while they exist and their new
    definitions may need it. Generated: new objects and columns, defaults
    and nullability, `varchar`/`numeric` widening (no rewrite), enum labels
    (added in place; removed or reordered by rebuilding the type), composite type attributes (added at
    the end in place, otherwise by rebuilding the type),
    identity kind and options, replica identities of tables and
    materialized views (set after a new index they use is built), sequence options, functions whose result or
    parameters change (dropped and created when nothing uses them), and
    dropping and recreating what holds no data. A possible rename is a question for
    the user: a dropped column and an added one of the same type in the
    same table (nullability, default and collation make the match
    stronger), or a dropped table and an added one with the same columns.
    The library returns the questions (`rename_questions`); the CLI asks on
    a terminal, and `--rename t.old=new`, `--rename t.old=` and
    `--no-renames` answer for scripts; unanswered questions refuse. A
    rename is applied to the current model before diffing, replacing the
    old name in definitions word by word (not inside string literals or
    other quoted identifiers) where PostgreSQL rewrites it (a
    column's: in its table and that table's partitions, partition keys
    and generated expressions included, and in the columns other tables' foreign keys
    reference); a wrong match only makes an
    object look changed, so it is dropped and recreated: the up SQL creates
    the desired definition and the down SQL the original one. Everything else that is ambiguous or loses data is listed in
    the report and at the end of the up SQL, never guessed, and left to a
    person: drops of tables, columns, sequences, types, schemas and
    extensions; other type changes; collation, generated and partitioning
    changes; a column becoming or ceasing to be an identity; data changes;
    unsupported objects. The result is numbered files that commit one after
    another (decision 2), so the generated migration needs no code and holds
    no long locks: enum labels added first (PostgreSQL cannot use a label in
    the transaction that adds it); the main changes; each new index on an
    existing table built concurrently in a file of its own (a `'...'`
    string holding a backslash written as `E'...'`, which the runner
    requires outside a transaction); checks and
    foreign keys on existing tables added `NOT VALID` (and any foreign key
    needing one of those new unique indexes, and those dropped in the main
    changes because the key they use is dropped there: matched by the
    referenced columns, or all of them when a key's columns cannot be read;
    a table dropped by hand loses them too, as its drop comes last), with a
    `NOT VALID` check for each column becoming `NOT NULL` (named per table
    and migration, so two shortened names never collide, and ending in
    `_check`: PostgreSQL 18's NOT NULL constraints, not in the model, are
    named `..._not_null` and keep the name through a column rename); then their validation and
    `SET NOT NULL`, which a validated check spares its scan. Not for
    partitioned tables or partitions, where PostgreSQL refuses these.
    A domain is rebuilt the same way (`recreate_type` takes the root type's
    key and its new `CREATE` statement) when PostgreSQL cannot change it in
    place: its base type or collation changes, or a check or `NOT NULL` is
    added while a stored column (of a table or materialized view, in the
    schema before or after) holds it in a container: an array of it or of a
    type built on it, a composite type or a table's row type with it, a
    domain over such an array (`held_in_containers`; `ALTER DOMAIN ... ADD
    CONSTRAINT`, `VALIDATE` and `SET NOT NULL` refuse that, a container no
    column stores does not count). A check added `NOT VALID` stays in place
    (PostgreSQL allows it, and moving the columns would check the rows).
    A table whose row type a stored column holds (directly, in an array,
    or through a composite type or domain built on it: `row_type_users`)
    cannot have a column's type changed at all, so such a rebuild is left
    to a person. A rebuilt domain gets its `NOT VALID` checks only after the
    columns have moved, as the move through the new domain would check the
    rows they skip. A materialized view's column types are not in the
    model, so one depending on a type built on the domain counts as
    holding it (at worst a needless rebuild). Each
    direction decides on its own (`domain_needs_rebuild`): dropping a check
    works in place, adding it back in the down SQL rebuilds.
    A composite type's attributes added at the end are added in place (and
    dropped in place by the down SQL: PostgreSQL allows both while columns
    use the type); dropping, reordering or retyping them rebuilds it the
    same way (PostgreSQL refuses `ALTER ATTRIBUTE ... TYPE` while a column
    uses the type and cannot reorder). Text would map attributes by
    position, so each composite type the rebuild renames aside gets a
    temporary `pg_temp` PL/pgSQL function building the new value by name,
    one field assignment each (`value."a" := ($1)."a"`, always quoted, as
    PL/pgSQL before 14 cannot assign to a field named like one of its own
    reserved words; an attribute only the new type has stays unset, so a
    `NOT NULL` domain is not checked, unless no attribute is kept: then they
    are set to `NULL` so a row of `NULL`s stays a row; `STRICT` so `NULL`
    stays `NULL`): an assignment converts as storing a value does,
    so a value too long for a `varchar(n)` fails where an explicit `CAST`
    would cut it. An assignment cast uses it (`CompositeShapes`,
    `conversion_cast`): columns
    move `USING column::new_type`, and PostgreSQL applies the cast inside
    arrays, through domains over it (a domain converts as its base type)
    and, through the attribute casts, in composite types holding it; a
    generated column of it needs no extra cast. A dropped attribute's values
    are lost and a retyped one's are cast (failing for a value that does not
    convert): the notes name them, as moving or converting values that must
    be kept is what a migration's code step is for (data conversion and
    clean-up, not schema changes). Views and routines the migration creates or changes that
    need the type or a table holding it may read a new attribute, so they
    (and what needs them) are created after the rebuild
    (`Phase::CreateAfterRebuild`, `Steps::needing`; a changed routine is
    dropped first, like a rebuilt view) and the rebuild leaves them out;
    the down SQL drops them before rebuilding the type back, which runs in
    the same step (`PendingRebuild::undo`), so the originals it restores
    afterwards read the old attributes. Composite types rebuilt one after
    another (one holding the other) see the earlier ones' new definitions.
    Left to a person (`composite_conflict`), as nothing else the migration
    adds can be ordered around the rebuild, and the down SQL's rebuild back
    creates the desired definitions with the old attributes: a domain's
    check or default, or a table's default, generated expression,
    constraint, index, trigger or policy, naming the type (`ROW(...)::type`
    maps by position; a typed `NULL` is fine) or an attribute only one side
    has, on what holds the type or reading what does (a policy's subquery);
    and anything but a view or routine, an index, trigger or policy
    included (`parts_depend_on`), that needs one created after the rebuild
    (a default calling such a routine).
    An attribute both sides have with the same type is safe to name: what
    is set again after the columns move is parsed against the new type. One
    whose type or collation changes is safe only in a definition the
    migration leaves unchanged (valid against both types); a new or changed
    one is added before the rebuild, and the rebuild back re-parses it
    against the old type. Views and routines reading the type through a
    routine taking or returning it, or through other views and routines
    (unchanged ones included), wait for the rebuild too. A rebuild (or the
    down SQL's rebuild back) keeping no attribute while a new one is of a
    `NOT NULL` domain is left to a person: every value would become a row
    of `NULL`s the domain refuses. A new attribute of such a domain left
    unset (others kept) holds `NULL` in existing values, as one added in
    place does; a later rebuild keeping it fails on those values until a
    code step fills them.
    Removing or reordering enum labels rebuilds the type at the end of the
    direction, when the schema is otherwise the target one (rename the old
    type, create the new one, move columns through text, drop the old one;
    what is left to a person is still there, so tables, columns, domains
    and composite types dropped by hand, column types changed by hand,
    composite types not yet rebuilt and domains whose base
    type or collation changes by hand count as they are in the database),
    dropping and recreating what blocks a column's type change: on the
    tables with a column of the type, their views, policies, triggers,
    checks, exclusion constraints and indexes (an expression comparing two
    such columns names no type but cannot be re-parsed while they change
    type one after the other; a replica identity using one of those indexes
    is set again, as dropping the index leaves the table without one); on any table, checks, indexes, column
    defaults and policies naming the type (their stored definitions would
    keep the old type alive) and policies naming those tables (a subquery
    may read their columns); and foreign keys between its columns. What the later files
    add is left out: it is created after the rebuild. The temporary name is
    `<name>__old`, shortened at a character boundary and numbered when taken. The down SQL mirrors it: labels the up SQL removed are added back
    in its first file, and a rebuild with the old labels runs last, after
    the originals are restored, so an added label is undone too (only when
    the up SQL rebuilt the type does its down SQL add removed labels back).
    Domains and composite types built on the enum (directly or through each
    other) are rebuilt with it: every old type is renamed aside first, the
    new ones are created from their definitions (which then name the new
    types), columns move through text (`::text::`, also for arrays and
    composites), and the old types are dropped, those built on others first.
    A partitioned table's column changes on all its partitions (its indexes
    are created again without `ON ONLY`; a partition counts as having its
    root table's columns, which the model lists on the root only, so its own
    views, policies, triggers, readers and a sub-partition key are found);
    PostgreSQL refuses the change for
    a partition key column, so a key using the enum is left to a person.
    Routines whose needs reach these types or their tables (a signature, a
    `BEGIN ATOMIC` body), and views and routines on those, are dropped and
    created again, with the defaults, checks, indexes, triggers and
    policies on any table that call them or read such a view (by name: an
    index, trigger or policy records no needs of its own). Everything the
    rebuild drops is ordered by its needs among them (`in_dependency_order`):
    dropped in reverse before the types change, created after. A generated
    column on the tables, or calling such a routine, blocks the type change
    (PostgreSQL 13-18 refuse to change a column a generated column reads,
    and a generated column cannot move `USING` an expression). From
    PostgreSQL 17 on (the server version the starting schema was read
    from: for `generate` the scratch server, which should be of
    production's major version) its
    expression is set aside (`SET EXPRESSION AS (NULL::type)`) as a rebuild
    item and set again after; one of the types themselves moves through a
    temporary `CREATE CAST (old AS new) WITH INOUT AS ASSIGNMENT`, dropped
    before the old types (PostgreSQL ignores casts to a domain, so one of a
    domain stays with a person). Before 17 they are left to a person. A
    domain's check or default calling a rebuilt routine is dropped and
    added again around it as a rebuild item (a domain rebuilt itself is
    created without them, before the routines); a check whose domain an
    array or composite type holds cannot be added back, so that is left to
    a person, as is a partition key using the types or calling a rebuilt routine (PostgreSQL
    refuses to change a key column). With `SchemaDiff::allow_table_rewrite`
    (`generate --allow-table-rewrite`; off by default, as copying a large
    table under an exclusive lock is a decision for a person) such a
    table's partition tree is rewritten instead, as one rebuild item:
    dropping it saves what it keeps, releases the sequences it owns and
    renames the tables aside; creating it creates them again bare
    (`render::create_table`), copies every row through the root (`::text::`
    for the changing types, `OVERRIDING SYSTEM VALUE` for an identity
    column, generated columns computed again) with row security disabled on
    the old root first (its policies would filter the copy, for its owner
    too when forced, and the rows would be lost with the old table), sets
    each identity sequence where the old one was (`pg_sequences`; the old
    sequence is renamed aside before the new table is created, so the new
    one takes its name, privileges and comment), drops the old tables
    (freeing the index and constraint names), then adds constraints, indexes,
    replica identity, triggers, row security and policies, owns the
    sequences again and restores owner, privileges and comments. Its
    foreign keys and those referencing it are items of their own, created
    once both ends exist; views and routines reading it are rebuilt. The
    old types are dropped only after every item is created again, as the
    old tables use them until the copy. A generated foreign key (added or
    validated) that references a table forcing row security runs with that
    forcing lifted around it (`foreign_key_checked`, checked at run time):
    PostgreSQL checks the rows against the referenced table as its owner,
    and a policy hiding rows from the owner would make the check fail. Materialized views the
    rebuild drops are created `WITH NO DATA` and filled at the end of the
    rebuild through `render::refreshes` (each after those it may read, also
    through a function; one that held no rows stays empty). Owners,
    privileges and comments are not in the model, but a generated migration
    keeps them for what it drops and creates again (views and routines
    rebuilt around a change, a function whose header changes, what an enum
    rebuild recreates, the types included): before the drop it records them
    in a temporary table of the file's transaction (`KeptObject::save`,
    `ON COMMIT DROP`, created at the start of the file), after the creation
    a `DO` block applies them (`KeptObject::restore`): unless the new
    object's ACL already equals the old one, it revokes what the new object
    grants (its defaults, `PUBLIC` included) and grants the old ACL exactly
    (`aclexplode`, grant options too), then column privileges and comments,
    and last the owner (`ALTER ... OWNER TO` moves the migration role's
    grants to it); a column the new object no longer has (a rebuilt view)
    is skipped. Comments on constraints, indexes, triggers and policies
    the rebuild or a rewrite drops and creates again are kept the same way
    (`KeptComment`). The values come from the database migrated, not from the
    schema `generate` read, so production's own grants survive. Before
    anything is written, the up SQL runs on a fresh build and the schema is
    compared with the desired one, and the down SQL must restore the
    build's schema; when work is left to a person, what is left may differ
    only by what a diff of it cannot generate either (a warning), so a
    generated statement missing next to a manual change still fails. The draft then goes through `verify` like any
    migration.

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
    phase        text NOT NULL,      -- pre_file_<n> | pre_done | code_done | post_file_<n> | post_done | aborting
    checkpoint   jsonb
);
CREATE TABLE migration_event_log (
    rid          uuid PRIMARY KEY,   -- uuid v7 generated in Rust: time of the event
    event_number bigint GENERATED ALWAYS AS IDENTITY UNIQUE,   -- order of events
    migration_id text NOT NULL,
    direction    text NOT NULL,
    event        text NOT NULL,       -- file_started, file_done, pre_done, code_done, completed, abort_started, aborted, stamped, recognised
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
