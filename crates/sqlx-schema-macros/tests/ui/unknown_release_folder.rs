// A release folder the settings file does not know, and an id that does not
// follow the naming scheme.
const MIGRATIONS: () = sqlx_schema_macros::embed_migrations!("fixtures/unknown_release_folder");

fn main() {}
