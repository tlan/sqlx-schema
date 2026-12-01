//! Squashing development migrations that have code: the example's R2
//! (0004_split_name and 0005_normalize_names, phased with code) turned into
//! development migrations of a copy, merged into one migration whose code
//! runs both originals' code with the SQL between them.

mod squash_support;
mod support;

use std::fs;
use std::path::Path;
use std::sync::Arc;

use sqlx_schema::layout::RecordKind;
use sqlx_schema::squash::{DraftMigration, SquashProposal, SquashRequest, VerifiedSquash};
use sqlx_schema::verify::{VerificationOptions, Verifier};
use sqlx_schema::{Direction, ExecutionMode, FaultInjector, FaultPoint, MigrationCatalog, Runner};
use sqlx_schema_example::ExampleVerificationHooks;
use squash_support::MigrationsCopy;
use support::TestServer;

/// A copy of the example whose development migrations are R2's, without
/// abort files, with the code files in the copy's `src/migrations/`.
fn copy_with_code_in_development() -> MigrationsCopy {
    let copy = MigrationsCopy::new("squash_code");
    let checksums = copy.catalog();
    let checksum = |id: &str| checksums.find_migration(id).unwrap().checksum.to_hex();
    for release in ["R1p3", "R2p1", "R3"] {
        fs::remove_dir_all(copy.release_folder(release)).unwrap();
    }
    fs::remove_dir_all(copy.development_folder()).unwrap();
    fs::rename(copy.release_folder("R2"), copy.development_folder()).unwrap();
    for id in ["0004_split_name", "0005_normalize_names"] {
        fs::remove_file(copy.development_folder().join(id).join("up.abort.sql")).unwrap();
    }
    let settings = format!(
        "naming = \"sequence\"\n\n[releases.R1]\n[releases.R1.checksums]\n0001_create_person = \"{}\"\n\n\
         [releases.R1p1]\nparent = \"R1\"\n[releases.R1p1.checksums]\n0002_add_email = \"{}\"\n\n\
         [releases.R1p2]\nparent = \"R1p1\"\n[releases.R1p2.checksums]\n0003_email_index = \"{}\"\n\n\
         [development]\nparent = \"R1p2\"\n",
        checksum("0001_create_person"),
        checksum("0002_add_email"),
        checksum("0003_email_index")
    );
    fs::write(copy.layout().settings_path(), settings).unwrap();
    let code = copy.path().join("src/migrations");
    fs::create_dir_all(&code).unwrap();
    let example_code = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/migrations");
    for file in ["m0004_split_name.rs", "m0005_normalize_names.rs", "m0006_document_whitespace.rs"] {
        fs::copy(example_code.join(file), code.join(file)).unwrap();
    }
    fs::write(
        code.join("mod.rs"),
        "//! Code.\npub mod m0004_split_name;\npub mod m0005_normalize_names;\npub mod m0006_document_whitespace;\n",
    )
    .unwrap();
    copy
}

async fn verifier(catalog: Arc<MigrationCatalog>, server: &TestServer, crash_checks: bool) -> Verifier {
    let options = VerificationOptions { crash_checks, ..VerificationOptions::default() };
    Verifier::builder(catalog, server.scratch_source())
        .hooks(Arc::new(ExampleVerificationHooks))
        .options(server.verification_options(options).await)
        .start()
        .await
        .unwrap()
}

#[tokio::test]
async fn migrations_with_code_merge_into_steps_that_resume_after_a_crash() {
    let copy = copy_with_code_in_development();
    let catalog = Arc::new(copy.catalog());
    let (proposal, draft) =
        SquashProposal::create(&catalog, copy.layout(), &SquashRequest { record: RecordKind::HashAndIds }).unwrap();
    // 0006 runs its code in one transaction, so it does not join the phased merge.
    assert_eq!(
        draft.to_string(),
        "merged 0004_squashed from 0004_split_name, 0005_normalize_names \
         (runs the code of 0004_split_name, 0005_normalize_names)\n\
         kept   0006_document_whitespace: nothing to merge it with"
    );
    let DraftMigration::Merged { code: Some(code), up_pre, up_post, .. } = &draft.migrations[0] else { panic!() };
    assert_eq!(code.up, ExecutionMode::Phased { resumable: true, abortable: false });
    assert!(
        up_pre[0].contains("-- from 0004_split_name/up.pre.sql")
            && up_post.last().is_some_and(|post| post.contains("0005_normalize_names/up.post.2.sql"))
    );
    let generated = fs::read_to_string(proposal.directory().join("code/m0004_squashed/mod.rs")).unwrap();
    assert!(generated.contains("pub mod m0004_split_name;\npub mod m0005_normalize_names;\n"), "{generated}");
    assert!(
        generated.contains(
            "    Step::Code(m0004_split_name::EXECUTION.code),\n    Step::Sql(r#\"-- from 0004_split_name/up.post.sql"
        ),
        "{generated}"
    );

    // The merged migration gives the same schema and data as the originals.
    let server = TestServer::start().await;
    let executable = proposal.executable(&catalog).unwrap();
    let check = verifier(catalog.clone(), &server, false).await;
    let report = check.verify_squash(&executable).await.unwrap();
    check.shutdown().await.unwrap();
    assert!(!report.has_failures(), "{report}");

    let merged_definition = executable.migrations[0].definition;
    assert_eq!(merged_definition.mode(Direction::Up), ExecutionMode::Phased { resumable: true, abortable: false });
    // An accept that fails after moving the code (here: where the new
    // settings file is written) undoes everything, empty folders included,
    // so the next accept is not blocked.
    let obstacle = proposal.directory().join(".settings.new");
    fs::create_dir(&obstacle).unwrap();
    let verified = VerifiedSquash { executable: executable.clone(), report: report.clone() };
    let failed = proposal.accept(&catalog, &verified).unwrap_err().to_string();
    assert!(failed.contains("nothing was changed"), "{failed}");
    assert!(!copy.path().join("src/migrations/m0004_squashed").exists());
    assert!(copy.path().join("src/migrations/m0004_split_name.rs").is_file());
    fs::remove_dir(&obstacle).unwrap();
    let proposal = SquashProposal::read(copy.layout()).unwrap();
    let accepted = proposal.accept(&catalog, &VerifiedSquash { executable, report }).unwrap();
    assert_eq!(accepted.removed_migrations, ["0004_split_name", "0005_normalize_names"]);

    // The originals' code files moved under the merged migration's code folder.
    let code = copy.path().join("src/migrations");
    assert!(
        code.join("m0004_squashed/mod.rs").is_file() && code.join("m0004_squashed/m0005_normalize_names.rs").is_file()
    );
    assert!(!code.join("m0004_split_name.rs").exists());
    let module = fs::read_to_string(code.join("mod.rs")).unwrap();
    assert_eq!(module, "//! Code.\npub mod m0006_document_whitespace;\npub mod m0004_squashed;\n");

    // Every check of the squashed set, crashes included: the merged code is
    // interrupted after each batch, resumed, and must end as a run without crash.
    let after = Arc::new(copy.catalog_with(&[merged_definition]));
    let check = verifier(after, &server, true).await;
    let report = check.run().await.unwrap();
    check.shutdown().await.unwrap();
    assert!(!report.has_failures(), "{report}");
    assert!(report.to_string().contains("0004_squashed"), "{report}");

    // Crashes later in the steps: in the SQL step between the two codes
    // (batch 4: split_name commits three batches of 1000 of the 2500
    // persons) and inside the second code (batch 5); each run resumes to
    // the same end.
    let after = Arc::new(copy.catalog_with(&[merged_definition]));
    let merged = sqlx_schema::MigrationId::new("0004_squashed");
    for batch in [4, 5, 6] {
        let database = server.create_database(&format!("squash_code_crash_{batch}")).await;
        let runner = |injector: Option<FaultInjector>| {
            let builder = Runner::builder(after.clone(), database.connect_options());
            match injector {
                Some(injector) => builder.fault_injector(Arc::new(injector)),
                None => builder,
            }
            .build()
            .unwrap()
        };
        runner(None).upgrade_to("R1").await.unwrap();
        database.seed("R1").await;
        runner(None).upgrade_to("R1p1").await.unwrap();
        database.seed("R1p1").await;
        let crash = FaultInjector::fail_at(merged, Direction::Up, FaultPoint::AfterBatch(batch));
        let crashed = runner(Some(crash)).upgrade().await;
        assert!(crashed.is_err(), "batch {batch}: expected a simulated crash");
        let half_done = runner(None).status().await.unwrap().half_done.unwrap();
        assert!(half_done.can_resume && !half_done.can_abort, "{half_done:?}");
        runner(None).resume().await.unwrap();
        assert_eq!(
            database.count("SELECT count(*) FROM person WHERE first_name IS NULL OR last_name IS NULL").await,
            0
        );
        assert_eq!(
            database
                .count("SELECT count(*) FROM person WHERE display_name <> trim(first_name || ' ' || last_name)")
                .await,
            0,
            "batch {batch}: normalize_names finished after the resume"
        );
    }
}
