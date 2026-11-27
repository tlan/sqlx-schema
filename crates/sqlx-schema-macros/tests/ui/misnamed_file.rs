// `up.sql` lacks the phase: it would be silently ignored if it compiled.
const MIGRATIONS: () = sqlx_schema_macros::embed_migrations!("fixtures/misnamed_file");

fn main() {}
