// migration.toml is no longer read: its contents belong in the settings file.
const MIGRATIONS: () = sqlx_schema_macros::embed_migrations!("fixtures/migration_file_not_used");

fn main() {}
