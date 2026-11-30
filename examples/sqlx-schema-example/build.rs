//! `catalog!()` sees edits of existing files on its own, but Cargo
//! cannot see new files in the directory; this makes it rebuild for those.

fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
