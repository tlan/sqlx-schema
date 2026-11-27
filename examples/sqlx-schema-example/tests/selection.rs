//! Releases built from a selection of migrations, on a copy of the
//! example's migrations directory: a main-line patch, backports (with a
//! declared code dependency and inherited definitions), staleness, reject,
//! and the optional verification on a database.

mod squash_support;
mod support;

use std::fs;
use std::sync::Arc;

use sqlx_schema::dependencies::DependencyGraph;
use sqlx_schema::selection::{SelectionKind, SelectionProposal, SelectionRequest};
use sqlx_schema::verify::{VerificationOptions, Verifier};
use sqlx_schema::{MigrationCatalog, MigrationId};
use sqlx_schema_example::ExampleVerificationHooks;
use squash_support::MigrationsCopy;
use support::TestServer;

/// The example's graph: declared dependencies plus those found in the SQL.
fn graph(catalog: &MigrationCatalog) -> DependencyGraph {
    DependencyGraph::for_catalog(catalog)
}

fn request(name: &str, parent: &str, migrations: &[&str], prefix: Option<&str>) -> SelectionRequest {
    SelectionRequest {
        release_name: name.to_owned(),
        parent: parent.to_owned(),
        migrations: migrations.iter().map(|id| (*id).to_owned()).collect(),
        copy_prefix: prefix.map(str::to_owned),
    }
}

#[test]
fn main_line_patch_moves_the_selection_and_its_dependencies_out_of_development() {
    let copy = MigrationsCopy::new("selection_main_line");
    let catalog = copy.catalog();
    let graph = graph(&catalog);
    let (proposal, plan) = SelectionProposal::create(
        &catalog,
        &graph,
        copy.path(),
        &request("R3p1", "R3", &["dev_0002_phone_index"], None),
    )
    .unwrap();
    assert_eq!(plan.kind, SelectionKind::MainLine);
    let ids: Vec<&str> = proposal.file().migrations.iter().map(|migration| migration.id.as_str()).collect();
    assert_eq!(ids, ["dev_0001_add_phone", "dev_0002_phone_index"], "dev_0002 needs the column dev_0001 adds");
    let needed_by = &proposal.file().migrations[0].needed_by;
    assert!(
        needed_by.len() == 1
            && needed_by[0].starts_with("dev_0002_phone_index: uses ")
            && needed_by[0].contains("person.phone"),
        "{needed_by:?}"
    );
    assert!(proposal.directory().join("selection.toml").is_file());

    let accepted = SelectionProposal::read(copy.path(), "R3p1").unwrap().accept(&catalog, &graph, None).unwrap();
    assert!(accepted.copied_migrations.is_empty(), "a main-line patch moves no files");
    assert!(!copy.path().join("proposals").exists());

    let after = copy.catalog();
    let release = after.tree().release(after.find_release("R3p1").unwrap());
    assert_eq!(release.parent.map(|parent| parent.as_str()), Some("R3"));
    assert_eq!(after.tree().main_head().as_str(), "R3p1");
    assert!(after.tree().release(after.tree().development()).migrations.is_empty());
    assert!(copy.releases_text().contains("# The release tree"), "comments are kept");
}

#[test]
fn backport_copies_a_code_migration_with_what_it_needs_and_links_the_originals() {
    let copy = MigrationsCopy::new("selection_backport");
    let catalog = copy.catalog();
    let graph = graph(&catalog);
    // r2_0002 has Rust code and declares a dependency on r2_0001; neither is on the R1 line.
    let (proposal, plan) = SelectionProposal::create(
        &catalog,
        &graph,
        copy.path(),
        &request("R1p4", "R1p3", &["r2_0002_normalize_names"], Some("r1p4")),
    )
    .unwrap();
    assert_eq!(plan.kind, SelectionKind::Backport);
    let ids: Vec<&str> = proposal.file().migrations.iter().map(|migration| migration.id.as_str()).collect();
    assert_eq!(ids, ["r1p4_0001_split_name", "r1p4_0002_normalize_names"]);
    assert!(
        plan.warnings
            .iter()
            .any(|warning| warning.contains("r2_0002_normalize_names") && warning.contains("has a MigrationDefinition"))
    );
    let manifest = fs::read_to_string(proposal.directory().join("r1p4_0002_normalize_names/migration.toml")).unwrap();
    assert!(
        manifest.contains("migration = \"r1p4_0001_split_name\""),
        "the dependency points at the copy:\n{manifest}"
    );
    assert!(manifest.contains("copy_of = \"r2_0002_normalize_names\""), "{manifest}");

    proposal.accept(&catalog, &graph, None).unwrap();
    let after = copy.catalog();
    let normalize = after.find_migration("r1p4_0002_normalize_names").unwrap();
    assert!(normalize.has_code(), "the copy inherits the original's MigrationDefinition");
    assert_eq!(
        normalize.mode(sqlx_schema::Direction::Up),
        catalog.find_migration("r2_0002_normalize_names").unwrap().mode(sqlx_schema::Direction::Up)
    );
    assert_eq!(
        after.migrations_made_unnecessary_by(MigrationId::new("r1p4_0001_split_name")),
        [MigrationId::new("r2_0001_split_name")]
    );
    assert!(copy.path().join("r1p4_0001_split_name/up.pre.sql").is_file());
}

#[test]
fn a_stale_proposal_is_refused_and_reject_removes_it() {
    let copy = MigrationsCopy::new("selection_stale");
    let catalog = copy.catalog();
    let graph = graph(&catalog);
    SelectionProposal::create(&catalog, &graph, copy.path(), &request("R3p1", "R3", &["dev_0001_add_phone"], None))
        .unwrap();
    // Someone edits the selected migration after the proposal was made.
    fs::write(copy.path().join("dev_0001_add_phone/up.pre.sql"), "ALTER TABLE person ADD COLUMN phone varchar(40);\n")
        .unwrap();
    let edited = copy.catalog();
    let error =
        SelectionProposal::read(copy.path(), "R3p1").unwrap().accept(&edited, &graph, None).unwrap_err().to_string();
    assert!(error.contains("out of date") && error.contains("dev_0001_add_phone changed"), "{error}");
    let releases_before = copy.releases_text();

    SelectionProposal::reject(copy.path(), "R3p1").unwrap();
    assert!(!copy.path().join("proposals").exists());
    assert_eq!(copy.releases_text(), releases_before, "reject changes nothing else");
    assert!(SelectionProposal::read(copy.path(), "R3p1").is_err());
}

#[tokio::test]
async fn the_resulting_catalog_can_be_verified_on_a_database_before_accepting() {
    let copy = MigrationsCopy::new("selection_verified");
    let catalog = copy.catalog();
    let graph = graph(&catalog);
    let (mut proposal, _) =
        SelectionProposal::create(&catalog, &graph, copy.path(), &request("R3p1", "R3", &["dev_0001_add_phone"], None))
            .unwrap();
    let resulting = proposal.resulting_catalog(&catalog, &graph).unwrap();

    let server = TestServer::start().await;
    let options = server.verification_options(VerificationOptions::default()).await;
    let verifier = Verifier::builder(Arc::new(resulting), server.scratch_source())
        .hooks(Arc::new(ExampleVerificationHooks))
        .options(options)
        .start()
        .await
        .unwrap();
    let report = verifier.run().await;
    verifier.shutdown().await.unwrap();
    let report = report.unwrap();
    assert!(!report.has_failures(), "{report}");

    proposal.record_verification(&report).unwrap();
    let recorded = SelectionProposal::read(copy.path(), "R3p1").unwrap();
    assert!(recorded.file().verification.as_ref().is_some_and(|verification| verification.passed));
    recorded.accept(&catalog, &graph, Some(&report)).unwrap();
}

#[test]
fn a_failed_accept_changes_nothing_and_can_be_retried() {
    let copy = MigrationsCopy::new("selection_failed_accept");
    let catalog = copy.catalog();
    let graph = graph(&catalog);
    let (proposal, _) = SelectionProposal::create(
        &catalog,
        &graph,
        copy.path(),
        &request("R1p4", "R1p3", &["dev_0001_add_phone"], Some("r1p4")),
    )
    .unwrap();
    // An obstacle where accept writes the new releases.toml before renaming
    // it into place: the copies have moved by then and must move back.
    let obstacle = proposal.directory().join("releases.toml");
    fs::create_dir(&obstacle).unwrap();
    let releases_before = copy.releases_text();

    let error = proposal.accept(&catalog, &graph, None).unwrap_err().to_string();
    assert!(error.contains("failed") && error.contains("nothing was changed"), "{error}");
    assert!(!copy.path().join("r1p4_0001_add_phone").exists(), "the copy moved back");
    assert!(copy.path().join("proposals/R1p4/r1p4_0001_add_phone/up.pre.sql").is_file());
    assert_eq!(copy.releases_text(), releases_before);

    fs::remove_dir(&obstacle).unwrap();
    let accepted = SelectionProposal::read(copy.path(), "R1p4").unwrap().accept(&catalog, &graph, None).unwrap();
    assert_eq!(accepted.copied_migrations, ["r1p4_0001_add_phone"]);
    assert!(accepted.leftover.is_none());
    assert!(copy.catalog().find_migration("r1p4_0001_add_phone").is_some());
}
