// Migration ids are `<prefix>_<description>` with the prefix of the naming scheme.
const MIGRATIONS: () = sqlx_schema_macros::embed_migrations!("fixtures/bad_migration_id");

fn main() {}
