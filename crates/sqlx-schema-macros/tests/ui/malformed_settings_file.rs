// Every problem of the settings file is reported at once.
const MIGRATIONS: () = sqlx_schema_macros::embed_migrations!("fixtures/malformed_settings_file");

fn main() {}
