// A listed migration without a directory, and a directory no release lists.
const MIGRATIONS: () = sqlx_schema_macros::embed_migrations!("fixtures/releases_disagree_with_directories");

fn main() {}
