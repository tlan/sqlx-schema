// Every entry of the migrations directory must be a migration directory.
const MIGRATIONS: () = sqlx_schema_macros::embed_migrations!("fixtures/not_a_directory");

fn main() {}
