//! Cutting a release on a copy of the example's migration set: development
//! becomes the release under the same ids, so a database that ran the
//! development migrations is at the new release without anything else.

mod squash_support;
mod support;

use std::fs;
use std::sync::Arc;

use sqlx_schema::layout::RecordKind;
use sqlx_schema::release_cut::ReleaseCut;
use sqlx_schema::{ReleaseMatch, Runner};
use squash_support::MigrationsCopy;
use support::TestServer;

#[tokio::test]
async fn a_cut_moves_development_into_the_release_and_a_lab_database_follows() {
    let copy = MigrationsCopy::new("release_cut");
    let catalog = copy.catalog();
    let settings_before = copy.settings_text();
    assert!(
        ReleaseCut::plan(&catalog, copy.layout(), "R3", RecordKind::Hash)
            .unwrap_err()
            .to_string()
            .contains("already exists")
    );
    assert!(
        ReleaseCut::plan(&catalog, copy.layout(), "r3", RecordKind::Hash).is_err(),
        "names differing only in case clash"
    );

    // A lab database built from the development migrations.
    let server = TestServer::start().await;
    let lab = server.create_database("release_cut_lab").await;
    lab.runner().upgrade_to("development").await.unwrap();

    let cut = ReleaseCut::plan(&catalog, copy.layout(), "R4", RecordKind::Hash).unwrap().apply().unwrap();
    assert_eq!(cut.to_string(), "release R4 cut (on R3) with 0010_add_phone, 0011_phone_index");
    assert!(copy.release_folder("R4").join("0010_add_phone/up.pre.sql").is_file());
    assert!(fs::read_dir(copy.development_folder()).map_or(true, |mut entries| entries.next().is_none()));
    let settings = copy.settings_text();
    assert!(settings.starts_with(&settings_before[..settings_before.find("# The unreleased work").unwrap()]));
    assert!(settings.contains("[releases.R4]\nparent = \"R3\"\n[releases.R4.checksums]\n0010_add_phone = \""));
    assert!(settings.contains("[development]\nparent = \"R4\""), "{settings}");

    // The catalog after the rebuild: R4 is the main head, with its checksums.
    let after = Arc::new(copy.catalog());
    let release_4 = after.find_release("R4").unwrap();
    assert_eq!(after.tree().main_head(), release_4);
    let runner = Runner::builder(after.clone(), lab.connect_options()).build().unwrap();
    assert_eq!(runner.status().await.unwrap().release, ReleaseMatch::Exactly(release_4), "nothing to stamp");

    // The binary still embeds the old tree, so it refuses to cut again until rebuilt.
    let stale = ReleaseCut::plan(&catalog, copy.layout(), "R5", RecordKind::Hash).unwrap_err().to_string();
    assert!(stale.contains("differ from this build"), "{stale}");
    assert!(
        ReleaseCut::plan(&after, copy.layout(), "R5", RecordKind::Hash)
            .unwrap_err()
            .to_string()
            .contains("no development migrations")
    );
}
