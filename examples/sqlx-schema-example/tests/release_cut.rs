//! Cutting a release on a copy of the example's migration set: development
//! becomes the release under the same ids, so a database that ran the
//! development migrations is at the new release without anything else.

mod squash_support;
mod support;

use std::fs;
use std::sync::Arc;

use sqlx_schema::layout::RecordKind;
use sqlx_schema::release_cut::ReleaseCut;
use sqlx_schema::schema::DatabaseSchema;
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

    // The schema of the development migrations (what `verify` builds).
    let mut connection = lab.connect().await;
    let built = DatabaseSchema::capture(&mut connection).await.unwrap();
    lab.close(connection).await;

    let cut = ReleaseCut::plan(&catalog, copy.layout(), "R4", RecordKind::Hash).unwrap().apply(&built).unwrap();
    assert_eq!(
        cut.to_string(),
        "release R4 cut (on R3) with 0010_add_phone, 0011_phone_index; expected schema: migrations/rel/R4/schema.json"
    );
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
    let expected = after.tree().release(release_4).expected_schema.expect("R4 has its expected schema");
    assert_eq!(expected.read().unwrap(), built);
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

/// A cut writes the schema verification built as the release's expected
/// schema; `verify` checks the file (and `schema.sql`) against a fresh
/// build, and the runner compares a database with it without a scratch
/// server, before and after upgrades, as the options say.
#[tokio::test]
async fn expected_schemas_are_written_verified_and_compared_with_databases() {
    use sqlx_schema::verify::{VerificationOptions, Verifier};
    use sqlx_schema::{Error, SchemaCheck, Warning};
    use sqlx_schema_example::ExampleVerificationHooks;

    let copy = MigrationsCopy::new("release_cut_expected_schema");
    // Also write schema.sql, and use YAML.
    let settings =
        copy.settings_text().replacen("\n[releases.", "\n[schema]\nformat = \"yaml\"\nsql = true\n\n[releases.", 1);
    fs::write(copy.layout().settings_path(), settings).unwrap();
    let catalog = Arc::new(copy.catalog());
    let server = TestServer::start().await;
    let verify = async |catalog: Arc<sqlx_schema::MigrationCatalog>| {
        let verifier = Verifier::builder(catalog, server.scratch_source())
            .hooks(Arc::new(ExampleVerificationHooks))
            .options(server.verification_options(VerificationOptions::default()).await)
            .start()
            .await
            .unwrap();
        let report = verifier.run().await.unwrap();
        verifier.shutdown().await.unwrap();
        report
    };
    let report = verify(catalog.clone()).await;
    assert!(!report.has_failures(), "{report}");
    let built = report.built_schema("development").unwrap();
    let cut = ReleaseCut::plan(&catalog, copy.layout(), "R4", RecordKind::Hash).unwrap().apply(built).unwrap();
    assert!(cut.to_string().ends_with("expected schema: migrations/rel/R4/schema.yaml, migrations/rel/R4/schema.sql"));

    let after = Arc::new(copy.catalog());
    let report = verify(after.clone()).await;
    assert!(!report.has_failures(), "{report}");
    let text = report.to_string();
    assert!(text.contains("PASS  R4: the expected schema file matches a fresh build"), "{text}");
    assert!(text.contains("PASS  R4: schema.sql renders the expected schema file"), "{text}");

    // An edited file fails verification.
    let schema_file = copy.release_folder("R4").join("schema.yaml");
    let original = fs::read_to_string(&schema_file).unwrap();
    fs::write(&schema_file, original.replacen("data_type: text", "data_type: integer", 1)).unwrap();
    let edited = verify(Arc::new(copy.catalog())).await;
    assert!(edited.has_failures());
    assert!(edited.to_string().contains("FAIL  R4: the expected schema file matches a fresh build"), "{edited}");
    assert!(edited.to_string().contains("FAIL  R4: schema.sql renders the expected schema file"), "{edited}");
    fs::write(&schema_file, original).unwrap();

    // A database at R4 matches; after a change outside the migrations it differs.
    let database = server.create_database("release_cut_expected_schema_lab").await;
    let runner = |before: SchemaCheck, after_upgrade: SchemaCheck| {
        Runner::builder(after.clone(), database.connect_options())
            .schema_check_before_upgrade(before)
            .schema_check_after_upgrade(after_upgrade)
            .build()
            .unwrap()
    };
    let outcome = runner(SchemaCheck::Warn, SchemaCheck::Refuse).upgrade().await.unwrap();
    assert!(
        outcome.warnings.iter().any(|warning| warning.to_string().contains("no migrations have run")),
        "a check that cannot run is a warning: {outcome}"
    );
    let verification = runner(SchemaCheck::NotChecked, SchemaCheck::NotChecked).verify_schema().await.unwrap();
    assert!(!verification.has_differences(), "{verification}");
    assert!(verification.to_string().starts_with("the schema matches R4's expected schema"), "{verification}");

    let mut connection = database.connect().await;
    sqlx_schema::sqlx::raw_sql("CREATE TABLE drift (id int)").execute(&mut connection).await.unwrap();
    database.close(connection).await;
    let verification = runner(SchemaCheck::NotChecked, SchemaCheck::NotChecked).verify_schema().await.unwrap();
    assert!(verification.has_differences());
    assert!(verification.to_string().contains("table public.drift: only in the second database"), "{verification}");

    let warned = runner(SchemaCheck::Warn, SchemaCheck::NotChecked).upgrade().await.unwrap();
    assert!(warned.warnings.iter().any(|warning| matches!(warning, Warning::Schema { .. })), "{warned}");
    let refused = runner(SchemaCheck::Refuse, SchemaCheck::NotChecked).upgrade().await.unwrap_err();
    assert!(matches!(refused, Error::SchemaDrift { .. }), "{refused}");
    assert!(refused.to_string().starts_with("before the upgrade, the schema differs from R4"), "{refused}");
    assert!(refused.to_string().ends_with("nothing was changed"), "{refused}");
}
