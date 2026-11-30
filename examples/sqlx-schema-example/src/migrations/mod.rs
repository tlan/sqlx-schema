//! Rust code of the migrations that need more than SQL: `m<id>.rs` belongs
//! to migration `<id>`, and its `EXECUTION` says how that migration runs
//! (see `sqlx_schema::catalog!`).

pub mod m0004_split_name;
pub mod m0005_normalize_names;
pub mod m0006_document_whitespace;
