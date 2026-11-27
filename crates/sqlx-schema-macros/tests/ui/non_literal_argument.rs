// The argument must be exactly one plain string literal.
const PATH: &str = "migrations";

const CONSTANT: () = sqlx_schema_macros::embed_migrations!(PATH);
const NESTED_MACRO: () = sqlx_schema_macros::embed_migrations!(concat!("migr", "ations"));
const TWO_LITERALS: () = sqlx_schema_macros::embed_migrations!("migrations", "more");
const NUMBER: () = sqlx_schema_macros::embed_migrations!(7);
const NOTHING: () = sqlx_schema_macros::embed_migrations!();
const RAW_STRING: () = sqlx_schema_macros::embed_migrations!(r"migrations");
const ESCAPE: () = sqlx_schema_macros::embed_migrations!("migra\tions");

fn main() {}
