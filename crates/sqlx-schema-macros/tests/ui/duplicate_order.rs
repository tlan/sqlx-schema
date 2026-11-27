// An unnumbered file counts as number 1, so these two files clash.
const MIGRATIONS: () = sqlx_schema_macros::embed_migrations!("fixtures/duplicate_order");

fn main() {}
