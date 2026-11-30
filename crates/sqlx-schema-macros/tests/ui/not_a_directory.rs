// The migrations folder holds only the release, development and proposals folders.
const MIGRATIONS: () = sqlx_schema_macros::embed_migrations!("fixtures/not_a_directory");

fn main() {}
