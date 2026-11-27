# Changelog

All notable changes are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## [Unreleased]

First version.

### Added

- Migrations as directories of pre, post and abort SQL files per direction,
  embedded at compile time with `embed_migrations!`, plus optional Rust code
  (`MigrationCode`) between the pre and post files.
- Single-transaction and phased execution; phased migrations record each
  phase in the same transaction as its work and can be resumed from a
  checkpoint or aborted after a crash.
- Releases as a tree with patch branches, declared in
  `migrations/releases.toml` and checked at compile time; `[[satisfies]]`
  links a backported fix to its forward-port so it never runs twice.
- Runner with maintenance mode (advisory lock, refuses while other client
  sessions are connected), checksums of shipped SQL, and revert.
- `verify`: builds every release from scratch and checks every upgrade path,
  reversibility, the `xmin` guard for sealed tables and, optionally, crash
  recovery, on an existing server or an embedded PostgreSQL.
- Release cuts with `squash propose` / `accept` / `reject`: a reviewable
  proposal, verified again on accept, that updates `releases.toml`; and `stamp`
  for developer databases.
- Command line (`sqlx_schema::cli`) for all of the above.
- A dependency graph between migrations: declared in an optional
  `migration.toml` per migration (checked by the catalog, kept by squash)
  and found in the SQL with PostgreSQL's parser, without a database;
  `dependencies` shows it.
- Releases from selected migrations (`release propose` / `accept` /
  `reject`): main-line patches and backports with automatic copies and
  `[[satisfies]]` links, verified on a database optionally.
- Supports PostgreSQL 13 and newer.
