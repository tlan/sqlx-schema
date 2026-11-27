// Migration ids may only contain lowercase letters, digits and `_`.
const MIGRATIONS: () = sqlx_schema_macros::embed_migrations!("fixtures/bad_migration_id");

fn main() {}
