//! The dependency graph of the example catalog: declared dependencies from
//! `migration.toml` plus those detected in the SQL (no database needed).

use sqlx_schema::MigrationId;
use sqlx_schema::dependencies::{DependencyEdge, DependencyGraph, DependencyReason, RUST_CODE};

fn id(text: &str) -> MigrationId {
    sqlx_schema_example::catalog().find_migration(text).expect("an example migration").id
}

fn edge_to<'graph>(
    graph: &'graph DependencyGraph,
    migration: &str,
    depends_on: &str,
) -> Option<&'graph DependencyEdge> {
    graph.dependencies_of(id(migration)).iter().find(|edge| edge.depends_on == id(depends_on))
}

#[test]
fn graph_has_declared_and_detected_edges() {
    let graph = DependencyGraph::for_catalog(&sqlx_schema_example::catalog());

    let declared = edge_to(&graph, "r2_0002_normalize_names", "r2_0001_split_name").expect("declared edge");
    assert!(matches!(&declared.reason, DependencyReason::Declared(reason) if reason.contains("NormalizeNames")));

    let detected = edge_to(&graph, "dev_0002_phone_index", "dev_0001_add_phone").expect("detected edge");
    assert_eq!(detected.reason, DependencyReason::Detected(vec!["column person.phone".to_owned()]));

    // Along the R1p3 line too, not only the main line.
    assert!(edge_to(&graph, "r1p3_0001_lowercase_email", "r1p1_0001_add_email").is_some());
    // Independent work stays independent.
    assert!(edge_to(&graph, "dev_0002_phone_index", "r2_0001_split_name").is_none());
    assert!(edge_to(&graph, "dev_0001_add_phone", "r1p1_0001_add_email").is_none());
}

#[test]
fn analyses_and_what_to_review_by_hand() {
    let graph = DependencyGraph::for_catalog(&sqlx_schema_example::catalog());
    assert!(graph.analysis(id("dev_0001_add_phone")).is_some_and(|analysis| analysis.is_complete()));
    assert!(DependencyGraph::default().analysis(id("dev_0001_add_phone")).is_none());

    // Every SQL statement of the example is analysed; only Rust code is not.
    let review: Vec<(&str, &str)> =
        graph.unanalysed().map(|(migration, statement)| (migration.as_str(), statement.file_name.as_str())).collect();
    assert_eq!(
        review,
        [
            ("r2_0001_split_name", RUST_CODE),
            ("r2_0002_normalize_names", RUST_CODE),
            ("r2_0003_document_whitespace", RUST_CODE),
        ]
    );
}

#[test]
fn touched_and_shared_objects() {
    let graph = DependencyGraph::for_catalog(&sqlx_schema_example::catalog());
    assert_eq!(
        graph.touched_objects(id("dev_0002_phone_index")),
        ["column person.phone", "index person_phone_index", "table person"]
    );
    assert_eq!(
        graph.shared_objects(id("dev_0002_phone_index"), id("dev_0001_add_phone")),
        ["column person.phone", "table person"]
    );
    // Both touch the person table, but nothing else.
    assert_eq!(graph.shared_objects(id("dev_0002_phone_index"), id("r1p2_0001_email_index")), ["table person"]);
    // A code-only migration touches nothing the SQL shows.
    assert!(graph.shared_objects(id("r2_0003_document_whitespace"), id("r1_0001_create_person")).is_empty());
}

#[test]
fn example_uses_only_what_its_migrations_create() {
    let catalog = sqlx_schema_example::catalog();
    let graph = DependencyGraph::for_catalog(&catalog);
    for migration in catalog.migrations() {
        assert_eq!(graph.undefined_uses(&catalog, migration.id), Vec::<String>::new(), "{}", migration.id);
    }
}
