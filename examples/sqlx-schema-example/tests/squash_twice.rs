//! Squashing a squash's result: databases that ran the originals and skipped
//! the build in between, or upgraded in between, are both recognised.

mod squash_support;
mod support;

use std::fs;
use std::sync::Arc;

use sqlx_schema::layout::RecordKind;
use sqlx_schema::squash::{SquashProposal, SquashRequest, VerifiedSquash};
use sqlx_schema::verify::{VerificationOptions, Verifier};
use sqlx_schema::{Error, MigrationCatalog, PlanError, ReleaseMatch, Runner};
use sqlx_schema_example::ExampleVerificationHooks;
use squash_support::MigrationsCopy;
use support::{TestDatabase, TestServer};

/// The link that keeps 0012 out of the first squash.
const LINK: &str = "0012_add_note = \"0007_lowercase_email\"\n";

/// A copy of the example with a third development migration, 0012, which
/// the first squash keeps because it is linked by `[satisfies]`.
fn copy_with_three_development_migrations(name: &str) -> MigrationsCopy {
    let copy = MigrationsCopy::new(name);
    add_third_development_migration(&copy);
    copy
}

fn add_third_development_migration(copy: &MigrationsCopy) {
    let note = copy.development_folder().join("0012_add_note");
    fs::create_dir_all(&note).unwrap();
    fs::write(note.join("up.pre.sql"), "ALTER TABLE person ADD COLUMN note text;\n").unwrap();
    fs::write(note.join("down.pre.sql"), "ALTER TABLE person DROP COLUMN note;\n").unwrap();
    let settings = copy.settings_text();
    let link = "[satisfies]\n0008_lowercase_email = \"0007_lowercase_email\"\n";
    assert!(settings.contains(link), "{settings}");
    fs::write(copy.layout().settings_path(), settings.replace(link, &format!("{link}{LINK}"))).unwrap();
}

/// Propose, verify and accept a squash of the copy's development migrations;
/// the migrations it added.
async fn squash(copy: &MigrationsCopy, server: &TestServer, record: RecordKind) -> Vec<String> {
    let catalog = Arc::new(copy.catalog());
    let (mut proposal, _) = SquashProposal::create(&catalog, copy.layout(), &SquashRequest { record }).unwrap();
    let executable = proposal.executable(&catalog).unwrap();
    let verifier = Verifier::builder(catalog.clone(), server.scratch_source())
        .hooks(Arc::new(ExampleVerificationHooks))
        .options(server.verification_options(VerificationOptions::default()).await)
        .start()
        .await
        .unwrap();
    let report = verifier.verify_squash(&executable).await.unwrap();
    verifier.shutdown().await.unwrap();
    assert!(!report.has_failures(), "{report}");
    proposal.record_verification(&report).unwrap();
    let proposal = SquashProposal::read(copy.layout()).unwrap();
    let verified = proposal.executable(&catalog).unwrap();
    proposal.accept(&catalog, &VerifiedSquash { executable: verified, report }).unwrap().added_migrations
}

fn runner(catalog: &Arc<MigrationCatalog>, database: &TestDatabase) -> Runner {
    Runner::builder(catalog.clone(), database.connect_options()).build().unwrap()
}

async fn squash_twice(name: &str, record: RecordKind) {
    let copy = MigrationsCopy::new(name);
    let server = TestServer::start().await;
    // Ran 0010 and 0011 before 0012 was written, and no build since.
    let behind = server.create_database(&format!("{name}_behind")).await;
    runner(&Arc::new(copy.catalog()), &behind).upgrade().await.unwrap();
    // Ran only 0010, before the first squash merged it with 0011.
    let partly = server.create_database(&format!("{name}_partly")).await;
    runner(&Arc::new(copy.catalog()), &partly).upgrade().await.unwrap();
    runner(&Arc::new(copy.catalog()), &partly).revert(1).await.unwrap();
    add_third_development_migration(&copy);
    // Ran 0010, 0011 and 0012, and skips the build between the squashes.
    let skipped = server.create_database(&format!("{name}_skipped")).await;
    runner(&Arc::new(copy.catalog()), &skipped).upgrade().await.unwrap();

    assert_eq!(squash(&copy, &server, record).await, ["0010_squashed"]);
    // Upgraded with the build between the squashes: it ran 0010_squashed.
    let between = server.create_database(&format!("{name}_between")).await;
    let middle = Arc::new(copy.catalog());
    runner(&middle, &between).upgrade().await.unwrap();
    assert!(runner(&middle, &skipped).status().await.unwrap().recognised_squashes.len() == 1);

    // 0012 may be merged now.
    fs::write(copy.layout().settings_path(), copy.settings_text().replace(LINK, "")).unwrap();
    let added = squash(&copy, &server, record).await;
    let [merged] = added.as_slice() else { panic!("{added:?}") };
    assert!(merged.starts_with("0010_squashed_") && merged.len() == "0010_squashed_".len() + 8, "{merged}");
    let settings = copy.settings_text();
    match record {
        // The first squash's record names 0010_squashed and keeps its checksum.
        RecordKind::HashAndIds => assert!(settings.contains("checksum = \""), "{settings}"),
        // It names nothing: it is keyed by the token of 0010_squashed.
        _ => assert!(!settings.contains("0010_squashed ="), "{settings}"),
    }

    let after = Arc::new(copy.catalog());
    let development = after.tree().development();
    for database in [&skipped, &between] {
        let status = runner(&after, database).status().await.unwrap();
        assert_eq!(status.release, ReleaseMatch::Exactly(development), "{status}");
        assert_eq!(status.recognised_squashes[0].migration.as_str(), merged.as_str(), "{status}");
        assert!(runner(&after, database).upgrade().await.unwrap().migrations.is_empty());
        let recorded = format!("SELECT count(*) FROM migration_state WHERE migration_id = '{merged}'");
        assert_eq!(database.count(&recorded).await, 1);
        assert_eq!(database.count("SELECT count(*) FROM migration_state WHERE migration_id LIKE '001%'").await, 1);
    }

    // What `behind` ran is in the merged migration only together with 0012,
    // which it never ran: an older build must bring it up first.
    let Err(Error::Plan(refused)) = runner(&after, &behind).upgrade().await else { panic!("upgraded") };
    // A build that has the first squash's result (from between the squashes) brings it up.
    let named = record == RecordKind::HashAndIds;
    let earlier: &[&str] = if named { &["0010_squashed"] } else { &[] };
    assert!(
        matches!(&refused, PlanError::ReplacedWithUnrunMigrations {
                migrations, replaced_by, earlier_squashes, unnamed_earlier_squash, other_unknown
            } if migrations == &["0010_add_phone", "0011_phone_index"] && replaced_by.is_empty()
                && earlier_squashes == earlier && *unnamed_earlier_squash != named && other_unknown.is_empty()),
        "{refused:?}"
    );
    let advice = if named { "one that has 0010_squashed" } else { "one from between the squash" };
    assert!(refused.to_string().contains(&format!("upgrade it first with an older build ({advice}")), "{refused}");
    // `status` gives the same advice.
    let status = runner(&after, &behind).status().await.unwrap();
    assert_eq!(status.unknown_migrations().as_ref(), Some(&refused));
    assert!(status.to_string().contains(&format!("\nadvice:    {refused}\n")), "{status}");
    assert!(runner(&after, &between).status().await.unwrap().unknown_migrations().is_none());

    // `partly` ran only part of what the first squash replaced: a build from
    // before that squash brings it up. A `hash` record does not say what it
    // replaced, so then only the general advice is possible.
    let Err(Error::Plan(refused)) = runner(&after, &partly).upgrade().await else { panic!("upgraded") };
    if named {
        assert!(
            matches!(&refused, PlanError::ReplacedWithUnrunMigrations {
                    migrations, replaced_by, earlier_squashes, unnamed_earlier_squash: false, other_unknown
                } if migrations == &["0010_add_phone"] && replaced_by == &["0010_squashed"]
                    && earlier_squashes.is_empty() && other_unknown.is_empty()),
            "{refused:?}"
        );
        assert!(
            refused
                .to_string()
                .contains("upgrade it first with an older build (one from before 0010_squashed replaced them)"),
            "{refused}"
        );
    } else {
        assert_eq!(
            refused,
            PlanError::MigrationsNotInCatalog {
                migrations: vec!["0010_add_phone".to_owned()],
                build_knows_none: false
            }
        );
    }
}

#[tokio::test]
async fn a_squash_of_a_squash_recognises_databases_by_name() {
    squash_twice("squash_twice_named", RecordKind::HashAndIds).await;
}

#[tokio::test]
async fn a_squash_of_a_squash_recognises_databases_by_fingerprint() {
    squash_twice("squash_twice_hashed", RecordKind::Hash).await;
}

#[tokio::test]
async fn a_squash_that_records_nothing_keeps_no_earlier_record() {
    let copy = copy_with_three_development_migrations("squash_twice_unrecorded");
    let server = TestServer::start().await;
    squash(&copy, &server, RecordKind::HashAndIds).await;
    fs::write(copy.layout().settings_path(), copy.settings_text().replace(LINK, "")).unwrap();
    squash(&copy, &server, RecordKind::None).await;
    let settings = copy.settings_text();
    assert!(!settings.contains("[squashed]") || !settings.contains("0010_squashed ="), "{settings}");
}

/// Add development migration `id`, which adds column `column`.
fn add_migration(copy: &MigrationsCopy, id: &str, column: &str) {
    let folder = copy.development_folder().join(id);
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("up.pre.sql"), format!("ALTER TABLE person ADD COLUMN {column} text;\n")).unwrap();
    fs::write(folder.join("down.pre.sql"), format!("ALTER TABLE person DROP COLUMN {column};\n")).unwrap();
}

/// Keep `migration` out of the next squash (linked by `[satisfies]`) instead of `instead_of`.
fn keep_out(copy: &MigrationsCopy, migration: &str, instead_of: &str) {
    let link = |id: &str| format!("{id} = \"0007_lowercase_email\"\n");
    let settings = copy.settings_text();
    assert!(settings.contains(&link(instead_of)), "{settings}");
    fs::write(copy.layout().settings_path(), settings.replace(&link(instead_of), &link(migration))).unwrap();
}

/// A squash recorded as nothing merges one of the two migrations an earlier
/// squash made: a named record that led only to that one goes, while with
/// `hash` records the other migration's record still takes the whole set.
async fn a_squash_that_records_nothing_merges_part_of_an_earlier_one(name: &str, record: RecordKind) {
    let copy = copy_with_three_development_migrations(name);
    let server = TestServer::start().await;
    assert_eq!(squash(&copy, &server, record).await, ["0010_squashed"]);
    // The second squash merges 0010_squashed with 0012, and 0014 with 0015,
    // around 0013, which it keeps.
    add_migration(&copy, "0013_add_tag", "tag");
    add_migration(&copy, "0014_add_label", "label");
    add_migration(&copy, "0015_add_mark", "mark");
    keep_out(&copy, "0013_add_tag", "0012_add_note");
    let added = squash(&copy, &server, record).await;
    let [first, second] = added.as_slice() else { panic!("{added:?}") };
    assert!(first.starts_with("0010_squashed_") && second == "0014_squashed", "{added:?}");
    let kept = |copy: &MigrationsCopy| match record {
        RecordKind::HashAndIds => copy.settings_text().contains("0010_squashed = {"),
        // Keyed by the token of 0010_squashed: one record of the later squash
        // with a `squashed_into`.
        _ => copy.settings_text().contains("squashed_into"),
    };
    assert!(kept(&copy), "{}", copy.settings_text());

    // The third squash merges the first of them with 0013 and records nothing.
    keep_out(&copy, "0014_squashed", "0013_add_tag");
    squash(&copy, &server, RecordKind::None).await;
    let settings = copy.settings_text();
    assert!(!settings.contains(&format!("{first} = {{")), "{settings}");
    assert!(settings.contains("0014_squashed = {"), "{settings}");
    assert_eq!(kept(&copy), record == RecordKind::Hash, "{settings}");
}

#[tokio::test]
async fn a_squash_that_records_nothing_drops_named_records_that_led_to_what_it_merged() {
    a_squash_that_records_nothing_merges_part_of_an_earlier_one("squash_part_named", RecordKind::HashAndIds).await;
}

#[tokio::test]
async fn a_squash_that_records_nothing_keeps_hash_records_another_migration_still_takes() {
    a_squash_that_records_nothing_merges_part_of_an_earlier_one("squash_part_hashed", RecordKind::Hash).await;
}
