// Without releases.toml the migrations belong to no release.
const MIGRATIONS: () = sqlx_schema_macros::embed_migrations!("fixtures/missing_releases_file");

fn main() {}
