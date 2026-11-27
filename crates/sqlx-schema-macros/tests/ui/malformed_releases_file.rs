// Every problem of releases.toml is reported at once.
const MIGRATIONS: () = sqlx_schema_macros::embed_migrations!("fixtures/malformed_releases_file");

fn main() {}
