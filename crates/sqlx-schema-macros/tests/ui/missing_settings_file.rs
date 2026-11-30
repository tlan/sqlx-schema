// Without a settings file there is no release tree. Without an argument the
// macro looks at the crate root (trybuild's project here), which has none.
const MIGRATIONS: () = sqlx_schema_macros::embed_migrations!();

fn main() {}
