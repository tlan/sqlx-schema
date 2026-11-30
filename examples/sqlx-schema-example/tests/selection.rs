//! Releases built from a selection of migrations, on a copy of the
//! example's migration set: a main-line patch, backports (with a
//! declared code dependency and inherited definitions), staleness, reject,
//! and the optional verification on a database.

mod squash_support;
mod support;

use std::fs;
use std::sync::Arc;

use sqlx_schema::dependencies::DependencyGraph;
use sqlx_schema::selection::{SelectionKind, SelectionProposal, SelectionRequest, VerifiedSelection};
use sqlx_schema::verify::{VerificationOptions, VerificationReport, Verifier};
use sqlx_schema::{MigrationCatalog, MigrationId};
use sqlx_schema_example::ExampleVerificationHooks;
use squash_support::MigrationsCopy;
use support::TestServer;

/// The example's graph: declared dependencies plus those found in the SQL.
fn graph(catalog: &MigrationCatalog) -> DependencyGraph {
    DependencyGraph::for_catalog(catalog)
}

fn request(name: &str, parent: &str, migrations: &[&str]) -> SelectionRequest {
    SelectionRequest {
        release_name: name.to_owned(),
        parent: parent.to_owned(),
        migrations: migrations.iter().map(|id| (*id).to_owned()).collect(),
    }
}

#[test]
fn main_line_patch_moves_the_selection_and_its_dependencies_out_of_development() {
    let copy = MigrationsCopy::new("selection_main_line");
    let catalog = copy.catalog();
    let graph = graph(&catalog);
    let (proposal, plan) =
        SelectionProposal::create(&catalog, &graph, copy.layout(), &request("R3p1", "R3", &["0011_phone_index"]))
            .unwrap();
    assert_eq!(plan.kind, SelectionKind::MainLine);
    let ids: Vec<&str> = proposal.file().migrations.iter().map(|migration| migration.id.as_str()).collect();
    assert_eq!(ids, ["0010_add_phone", "0011_phone_index"], "0011 needs the column 0010 adds");
    let needed_by = &proposal.file().migrations[0].needed_by;
    assert!(
        needed_by.len() == 1
            && needed_by[0].starts_with("0011_phone_index: uses ")
            && needed_by[0].contains("person.phone"),
        "{needed_by:?}"
    );
    assert!(proposal.directory().join("selection.toml").is_file());

    let accepted = SelectionProposal::read(copy.layout(), "R3p1").unwrap().accept(&catalog, &graph, None).unwrap();
    assert!(accepted.copied_migrations.is_empty(), "a main-line patch copies nothing");
    assert!(!copy.proposals_folder().exists());
    // The migrations moved, under the same ids, from dev/ to rel/R3p1/.
    assert!(copy.release_folder("R3p1").join("0010_add_phone/up.pre.sql").is_file());
    assert!(!copy.development_folder().join("0010_add_phone").exists());

    let after = copy.catalog();
    let release = after.tree().release(after.find_release("R3p1").unwrap());
    assert_eq!(release.parent.map(|parent| parent.as_str()), Some("R3"));
    assert_eq!(after.tree().main_head().as_str(), "R3p1");
    assert!(after.tree().release(after.tree().development()).migrations.is_empty());
    let settings = copy.settings_text();
    assert!(settings.contains("# The unreleased work"), "comments are kept:\n{settings}");
    assert!(settings.contains("[releases.R3p1]\nparent = \"R3\"\n"), "{settings}");
    assert!(settings.contains("[development]\nparent = \"R3p1\""), "{settings}");
}

#[test]
fn backport_copies_a_code_migration_with_what_it_needs_and_links_the_originals() {
    let copy = MigrationsCopy::new("selection_backport");
    let catalog = copy.catalog();
    let graph = graph(&catalog);
    // 0005 has Rust code and declares a dependency on 0004; neither is on the R1 line.
    let (proposal, plan) =
        SelectionProposal::create(&catalog, &graph, copy.layout(), &request("R1p4", "R1p3", &["0005_normalize_names"]))
            .unwrap();
    assert_eq!(plan.kind, SelectionKind::Backport);
    let ids: Vec<&str> = proposal.file().migrations.iter().map(|migration| migration.id.as_str()).collect();
    // New ids after the highest one, with the originals' descriptions.
    assert_eq!(ids, ["0012_split_name", "0013_normalize_names"]);
    assert!(
        plan.warnings
            .iter()
            .any(|warning| warning.contains("0005_normalize_names") && warning.contains("has a MigrationDefinition"))
    );
    assert!(proposal.directory().join("0013_normalize_names/up.pre.1.sql").is_file());

    proposal.accept(&catalog, &graph, None).unwrap();
    let settings = copy.settings_text();
    assert!(settings.contains("0013_normalize_names = \"0005_normalize_names\""), "the copy is recorded:\n{settings}");
    assert!(
        settings.contains("0013_normalize_names = [{ on = \"0012_split_name\""),
        "the dependency points at the copy:\n{settings}"
    );
    let after = copy.catalog();
    let normalize = after.find_migration("0013_normalize_names").unwrap();
    assert!(normalize.has_code(), "the copy inherits the original's MigrationDefinition");
    assert_eq!(
        normalize.mode(sqlx_schema::Direction::Up),
        catalog.find_migration("0005_normalize_names").unwrap().mode(sqlx_schema::Direction::Up)
    );
    assert_eq!(
        after.migrations_made_unnecessary_by(MigrationId::new("0012_split_name")),
        [MigrationId::new("0004_split_name")]
    );
    assert!(copy.release_folder("R1p4").join("0012_split_name/up.pre.sql").is_file());
}

#[test]
fn a_stale_proposal_is_refused_and_reject_removes_it() {
    let copy = MigrationsCopy::new("selection_stale");
    let catalog = copy.catalog();
    let graph = graph(&catalog);
    SelectionProposal::create(&catalog, &graph, copy.layout(), &request("R3p1", "R3", &["0010_add_phone"])).unwrap();
    // Someone edits the selected migration after the proposal was made.
    fs::write(
        copy.development_folder().join("0010_add_phone/up.pre.sql"),
        "ALTER TABLE person ADD COLUMN phone varchar(40);\n",
    )
    .unwrap();
    let edited = copy.catalog();
    let error =
        SelectionProposal::read(copy.layout(), "R3p1").unwrap().accept(&edited, &graph, None).unwrap_err().to_string();
    assert!(error.contains("out of date") && error.contains("0010_add_phone changed"), "{error}");
    let settings_before = copy.settings_text();

    SelectionProposal::reject(copy.layout(), "R3p1").unwrap();
    assert!(!copy.proposals_folder().exists());
    assert_eq!(copy.settings_text(), settings_before, "reject changes nothing else");
    assert!(SelectionProposal::read(copy.layout(), "R3p1").is_err());
}

#[tokio::test]
async fn the_resulting_catalog_can_be_verified_on_a_database_before_accepting() {
    let copy = MigrationsCopy::new("selection_verified");
    let catalog = copy.catalog();
    let graph = graph(&catalog);
    let (mut proposal, _) =
        SelectionProposal::create(&catalog, &graph, copy.layout(), &request("R3p1", "R3", &["0010_add_phone"]))
            .unwrap();
    let resulting = Arc::new(proposal.resulting_catalog(&catalog, &graph).unwrap());

    let server = TestServer::start().await;
    let options = server.verification_options(VerificationOptions::default()).await;
    let verifier = Verifier::builder(resulting.clone(), server.scratch_source())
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
    let recorded = SelectionProposal::read(copy.layout(), "R3p1").unwrap();
    assert!(recorded.file().verification.as_ref().is_some_and(|verification| verification.passed));
    recorded.accept(&catalog, &graph, Some(&VerifiedSelection { catalog: resulting, report })).unwrap();
}

#[test]
fn a_copy_edited_during_verification_is_refused() {
    let copy = MigrationsCopy::new("selection_edited_while_verified");
    let catalog = copy.catalog();
    let graph = graph(&catalog);
    let (proposal, _) =
        SelectionProposal::create(&catalog, &graph, copy.layout(), &request("R1p4", "R1p3", &["0004_split_name"]))
            .unwrap();
    // Verified (here: a passing report for the catalog built from the
    // files as they were), then edited before accept reads them again.
    let verified = VerifiedSelection {
        catalog: Arc::new(proposal.resulting_catalog(&catalog, &graph).unwrap()),
        report: VerificationReport::default(),
    };
    let edited = proposal.directory().join("0012_split_name").join("up.pre.sql");
    fs::write(&edited, fs::read_to_string(&edited).unwrap() + "\nDROP TABLE person;\n").unwrap();

    let error = proposal.accept(&catalog, &graph, Some(&verified)).unwrap_err().to_string();
    assert!(error.contains("changed while it was verified (0012_split_name)"), "{error}");
    assert!(!copy.release_folder("R1p4").exists(), "nothing was copied");
}

#[test]
fn a_verified_backport_of_a_migration_with_its_own_definition_is_accepted() {
    let copy = MigrationsCopy::new("selection_verified_code_backport");
    let catalog = copy.catalog();
    let graph = graph(&catalog);
    // 0005 is phased with code: its copies run with that definition.
    let (proposal, _) =
        SelectionProposal::create(&catalog, &graph, copy.layout(), &request("R1p4", "R1p3", &["0005_normalize_names"]))
            .unwrap();
    let verified = VerifiedSelection {
        catalog: Arc::new(proposal.resulting_catalog(&catalog, &graph).unwrap()),
        report: VerificationReport::default(),
    };
    proposal.accept(&catalog, &graph, Some(&verified)).unwrap();
}

#[test]
fn an_invalid_selection_file_is_named_with_every_problem() {
    let copy = MigrationsCopy::new("selection_invalid_file");
    let catalog = copy.catalog();
    let graph = graph(&catalog);
    let (proposal, _) =
        SelectionProposal::create(&catalog, &graph, copy.layout(), &request("R3p1", "R3", &["0010_add_phone"]))
            .unwrap();
    let file = proposal.directory().join("selection.toml");
    fs::write(&file, "kind = 1\nrelease = \"R3p1\"\n").unwrap();
    let error = SelectionProposal::read(copy.layout(), "R3p1").unwrap_err().to_string();
    assert!(error.starts_with(&format!("{} is invalid: ", file.display())), "{error}");
    assert!(error.contains("`kind` must be a string") && error.contains("`parent` must be a string"), "{error}");
}

#[test]
fn a_failed_accept_changes_nothing_and_can_be_retried() {
    let copy = MigrationsCopy::new("selection_failed_accept");
    let catalog = copy.catalog();
    let graph = graph(&catalog);
    let (proposal, _) =
        SelectionProposal::create(&catalog, &graph, copy.layout(), &request("R1p4", "R1p3", &["0010_add_phone"]))
            .unwrap();
    // An obstacle where accept writes the new settings file before renaming
    // it into place: the copies have moved by then and must move back.
    let obstacle = proposal.directory().join(".settings.new");
    fs::create_dir(&obstacle).unwrap();
    let settings_before = copy.settings_text();

    let error = proposal.accept(&catalog, &graph, None).unwrap_err().to_string();
    assert!(error.contains("failed") && error.contains("nothing was changed"), "{error}");
    assert!(!copy.release_folder("R1p4").exists(), "the copy moved back");
    assert!(copy.proposals_folder().join("R1p4/0012_add_phone/up.pre.sql").is_file());
    assert_eq!(copy.settings_text(), settings_before);

    fs::remove_dir(&obstacle).unwrap();
    let accepted = SelectionProposal::read(copy.layout(), "R1p4").unwrap().accept(&catalog, &graph, None).unwrap();
    assert_eq!(accepted.copied_migrations, ["0012_add_phone"]);
    assert!(accepted.leftover.is_none());
    assert!(copy.catalog().find_migration("0012_add_phone").is_some());
}
