//! Retiring the end-of-life releases of a copy of the example: R2's lineage
//! becomes one baseline, R1p3 (a side line) goes, and databases at R3 go on.

mod squash_support;
mod support;

use std::sync::Arc;

use sqlx_schema::layout::RecordKind;
use sqlx_schema::release_retire::{ReleaseRetirement, RetireRequest};
use sqlx_schema::verify::{VerificationOptions, Verifier};
use sqlx_schema::{MigrationId, ReleaseMatch, Runner};
use sqlx_schema_example::ExampleVerificationHooks;
use squash_support::MigrationsCopy;
use support::{TestDatabase, TestServer};

fn request(into: &str, retire: &[&str], record: RecordKind) -> RetireRequest {
    RetireRequest { into: into.to_owned(), retire: retire.iter().map(|name| (*name).to_owned()).collect(), record }
}

#[tokio::test]
async fn retiring_folds_the_history_into_a_baseline_that_running_databases_recognise() {
    let copy = MigrationsCopy::new("release_retire");
    let catalog = Arc::new(copy.catalog());
    let refused =
        |request: RetireRequest| ReleaseRetirement::plan(&catalog, copy.layout(), &request).unwrap_err().to_string();
    assert!(refused(request("R2", &[], RecordKind::Hash)).contains("releases R1p3 do not lead to R2"));
    assert!(refused(request("R2", &["R1p3"], RecordKind::None)).contains("record it as hash or hash+ids"));
    assert!(refused(request("R1", &[], RecordKind::Hash)).contains("is the root already"));
    assert!(refused(request("R1p3", &[], RecordKind::Hash)).contains("is not on the main line"));
    assert!(
        refused(request("R2", &["R1p3", "R3"], RecordKind::Hash)).contains("`R3` is not a release on another line")
    );

    let server = TestServer::start().await;
    let at_release_3 = server.create_database("retire_release_3").await;
    at_release_3.runner().upgrade_to("R3").await.unwrap();
    let at_patch_3 = server.create_database("retire_release_1_patch_3").await;
    at_patch_3.runner().upgrade_to("R1p3").await.unwrap();
    // A database that went R1p3 -> R3: it ran 0007 (R1p3's fix) instead of 0008.
    let via_patch_3 = server.create_database("retire_via_release_1_patch_3").await;
    via_patch_3.runner().upgrade_to("R1p3").await.unwrap();
    via_patch_3.runner().upgrade_to("R3").await.unwrap();

    let retirement =
        ReleaseRetirement::plan(&catalog, copy.layout(), &request("R2", &["R1p3"], RecordKind::Hash)).unwrap();
    assert_eq!(retirement.baseline().migration_id, "0001_baseline");
    let verifier = Verifier::builder(catalog.clone(), server.scratch_source())
        .hooks(Arc::new(ExampleVerificationHooks))
        .options(server.verification_options(VerificationOptions::default()).await)
        .start()
        .await
        .unwrap();
    let report = verifier.verify_squash(retirement.executable()).await.unwrap();
    verifier.shutdown().await.unwrap();
    assert!(!report.has_failures(), "{report}");
    let retired = retirement.apply(&catalog, report.built_schema("squash")).unwrap();
    assert_eq!(retired.retired_releases, ["R1", "R1p1", "R1p2", "R1p3"]);
    // R2 was cut before releases had expected schemas: the retirement writes one.
    assert!(copy.release_folder("R2").join("schema.json").is_file());
    assert!(retired.to_string().starts_with("R2 is the root now, with 0001_baseline in place of 7 migrations"));

    let settings = copy.settings_text();
    assert!(settings.contains("[releases.R2]\n[releases.R2.checksums]\n0001_baseline = \""), "{settings}");
    assert!(!settings.contains("[releases.R1"), "{settings}");
    assert!(settings.contains("0001_baseline = { hash = \""), "{settings}");
    assert!(!settings.contains("[satisfies]\n0008"), "the satisfies link to a retired migration goes:\n{settings}");
    assert!(
        settings.contains("0008_lowercase_email = { replaced = { 0007_lowercase_email = \""),
        "the forward-port stands for the retired fix:\n{settings}"
    );
    assert!(copy.release_folder("R2").join("0001_baseline/up.pre.sql").is_file());
    assert!(!copy.release_folder("R2").join("0004_split_name").exists());
    assert!(!copy.release_folder("R1").exists() && !copy.release_folder("R1p3").exists());
    assert!(!copy.proposals_folder().join(".retire").exists());

    let after = Arc::new(copy.catalog());
    let runner = |database: &TestDatabase| Runner::builder(after.clone(), database.connect_options()).build().unwrap();
    // A database at R3 ran exactly what the baseline replaced.
    let status = runner(&at_release_3).status().await.unwrap();
    assert_eq!(status.release, ReleaseMatch::Exactly(after.find_release("R3").unwrap()), "{status}");
    assert!(runner(&at_release_3).upgrade_to("R3").await.unwrap().migrations.is_empty());
    assert_eq!(
        at_release_3.count("SELECT count(*) FROM migration_state WHERE migration_id = '0001_baseline'").await,
        1
    );
    // So does one that came by way of the retired side line.
    let status = runner(&via_patch_3).status().await.unwrap();
    assert_eq!(status.release, ReleaseMatch::Exactly(after.find_release("R3").unwrap()), "{status}");
    assert!(runner(&via_patch_3).upgrade_to("R3").await.unwrap().migrations.is_empty());
    // A database at a retired release must upgrade with an older build first.
    assert!(matches!(runner(&at_patch_3).status().await.unwrap().release, ReleaseMatch::HasUnknownMigrations(_)));
    // A fresh database starts from the baseline.
    let fresh = server.create_database("retire_fresh").await;
    let outcome = runner(&fresh).upgrade_to("R3").await.unwrap();
    let ids = ["0001_baseline", "0008_lowercase_email", "0009_display_name_index"].map(MigrationId::new);
    assert_eq!(outcome.migrations, ids);
}

#[test]
fn a_retirement_refuses_files_changed_since_it_was_planned() {
    let copy = MigrationsCopy::new("release_retire_changed");
    let catalog = Arc::new(copy.catalog());
    let retirement =
        ReleaseRetirement::plan(&catalog, copy.layout(), &request("R2", &["R1p3"], RecordKind::Hash)).unwrap();
    // Edited during the verification.
    let edited = copy.release_folder("R1").join("0001_create_person/up.pre.sql");
    std::fs::write(&edited, std::fs::read_to_string(&edited).unwrap() + "\nCREATE TABLE extra (x int);\n").unwrap();
    let error = retirement.apply(&catalog, None).unwrap_err().to_string();
    assert!(error.contains("differ from this build"), "{error}");
    assert!(copy.release_folder("R1").exists(), "nothing was changed");
}

#[test]
fn a_retirement_refuses_migration_code_that_differs_from_the_build() {
    let copy = MigrationsCopy::new("release_retire_code_changed");
    let catalog = Arc::new(copy.catalog());
    // Edited after the binary was built: its checksum would be recorded wrong.
    let code = copy.path().join("src").join("migrations").join("m0004_split_name.rs");
    std::fs::write(&code, std::fs::read_to_string(&code).unwrap() + "\n// edited\n").unwrap();
    let error = ReleaseRetirement::plan(&catalog, copy.layout(), &request("R2", &["R1p3"], RecordKind::Hash))
        .unwrap_err()
        .to_string();
    assert!(error.contains("the code of 0004_split_name differs"), "{error}");
}

#[test]
fn a_retirement_keeps_the_holding_folder_of_one_that_could_not_be_undone() {
    let copy = MigrationsCopy::new("release_retire_holding_left");
    let catalog = Arc::new(copy.catalog());
    let retirement =
        ReleaseRetirement::plan(&catalog, copy.layout(), &request("R2", &["R1p3"], RecordKind::Hash)).unwrap();
    // The only copy of a code file an earlier, failed retirement could not move back.
    let stranded = copy.proposals_folder().join(".retire").join("code").join("m0004_split_name.rs");
    std::fs::create_dir_all(stranded.parent().unwrap()).unwrap();
    std::fs::write(&stranded, "// stranded\n").unwrap();
    let error = retirement.apply(&catalog, None).unwrap_err().to_string();
    assert!(error.contains("left from an earlier retirement"), "{error}");
    assert!(stranded.is_file());
    assert!(copy.release_folder("R1").exists(), "nothing was changed");
}

#[test]
fn a_retirement_edits_a_module_file_beside_the_code_folder() {
    let copy = MigrationsCopy::new("release_retire_module_beside");
    let catalog = Arc::new(copy.catalog());
    let source = copy.path().join("src");
    std::fs::rename(source.join("migrations").join("mod.rs"), source.join("migrations.rs")).unwrap();
    let retirement =
        ReleaseRetirement::plan(&catalog, copy.layout(), &request("R2", &["R1p3"], RecordKind::Hash)).unwrap();
    retirement.apply(&catalog, None).unwrap();
    let module = std::fs::read_to_string(source.join("migrations.rs")).unwrap();
    assert!(!module.contains("mod m0004_split_name"), "{module}");
    assert!(!source.join("migrations").join("mod.rs").exists());
}

#[test]
fn a_kept_backport_copy_keeps_the_code_of_its_retired_original() {
    let copy = MigrationsCopy::new("release_retire_copy_code");
    // 0008 (R2p1, kept) is a backport copy of 0007 (R1p3, retired), whose code it runs.
    let code_text: &'static str = "//! The code of 0007_lowercase_email.\n";
    let code = copy.path().join("src").join("migrations");
    std::fs::write(code.join("m0007_lowercase_email.rs"), code_text).unwrap();
    let module = code.join("mod.rs");
    std::fs::write(&module, std::fs::read_to_string(&module).unwrap() + "pub mod m0007_lowercase_email;\n").unwrap();
    let definition = |id: &'static str| sqlx_schema::MigrationDefinition {
        code_source: Some(code_text),
        ..sqlx_schema::MigrationDefinition::defaults(id)
    };
    // The code is part of the checksums: record them as a release would have.
    let before = copy.catalog();
    let files = before.find_migration("0007_lowercase_email").unwrap().files;
    let checksum = sqlx_schema::MigrationChecksum::of(files, &definition("0007_lowercase_email")).to_hex();
    let settings = copy.settings_text();
    let without_checksums: String = settings
        .lines()
        .filter(|line| !line.starts_with("0007_lowercase_email = \"") && !line.starts_with("0008_lowercase_email = \""))
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(
        copy.layout().settings_path(),
        format!("{without_checksums}\n[copies]\n0008_lowercase_email = \"0007_lowercase_email\"\n"),
    )
    .unwrap();
    let settings = copy
        .settings_text()
        .replace(
            "[releases.R1p3.checksums]\n",
            &format!("[releases.R1p3.checksums]\n0007_lowercase_email = \"{checksum}\"\n"),
        )
        .replace(
            "[releases.R2p1.checksums]\n",
            &format!("[releases.R2p1.checksums]\n0008_lowercase_email = \"{checksum}\"\n"),
        );
    std::fs::write(copy.layout().settings_path(), settings).unwrap();

    let catalog = Arc::new(copy.catalog_with(&[definition("0007_lowercase_email")]));
    let retirement =
        ReleaseRetirement::plan(&catalog, copy.layout(), &request("R2", &["R1p3"], RecordKind::Hash)).unwrap();
    let retired = retirement.apply(&catalog, None).unwrap();
    assert!(
        retired
            .to_string()
            .contains("moved: src/migrations/m0007_lowercase_email.rs -> src/migrations/m0008_lowercase_email.rs"),
        "{retired}"
    );
    assert_eq!(std::fs::read_to_string(code.join("m0008_lowercase_email.rs")).unwrap(), code_text);
    let module = std::fs::read_to_string(&module).unwrap();
    assert!(module.contains("pub mod m0008_lowercase_email;") && !module.contains("m0007"), "{module}");
    // The copy has its own code now, with the checksum R2p1 recorded.
    let after = copy.catalog_with(&[definition("0008_lowercase_email")]);
    assert_eq!(after.find_migration("0008_lowercase_email").unwrap().checksum.to_hex(), checksum);
    sqlx_schema::source_check::ensure_source_matches(&after, copy.layout(), []).unwrap();
}

#[test]
fn a_retirement_that_fails_before_moving_anything_leaves_no_holding_folder() {
    let copy = MigrationsCopy::new("release_retire_early_failure");
    let catalog = Arc::new(copy.catalog());
    let module = copy.path().join("src").join("migrations").join("mod.rs");
    let text = std::fs::read_to_string(&module).unwrap();
    // A module file that cannot be read.
    std::fs::remove_file(&module).unwrap();
    std::fs::create_dir(&module).unwrap();
    let retirement =
        ReleaseRetirement::plan(&catalog, copy.layout(), &request("R2", &["R1p3"], RecordKind::Hash)).unwrap();
    assert!(retirement.apply(&catalog, None).is_err());
    assert!(!copy.proposals_folder().join(".retire").exists());

    std::fs::remove_dir(&module).unwrap();
    std::fs::write(&module, text).unwrap();
    let retirement =
        ReleaseRetirement::plan(&catalog, copy.layout(), &request("R2", &["R1p3"], RecordKind::Hash)).unwrap();
    retirement.apply(&catalog, None).unwrap();
}
