// A declared dependency must say why.
const MIGRATIONS: () = sqlx_schema_macros::embed_migrations!("fixtures/malformed_migration_file");

fn main() {}
