//! Verification against a real PostgreSQL server (see `support`): the
//! example passes, deliberately broken catalogs fail with the right check,
//! and a squash proposal is verified, accepted (or refused), and a
//! development database that ran the replaced migrations is recognised (or
//! stamped).

mod squash_support;
mod support;

use std::fs;

use std::sync::Arc;

use sqlx_schema::layout::RecordKind;
use sqlx_schema::sqlx::PgConnection;
use sqlx_schema::squash::{DraftMigration, SquashProposal, SquashRequest, VerifiedSquash};
use sqlx_schema::verify::{CheckOutcome, VerificationHooks, VerificationOptions, VerificationReport, Verifier};
use sqlx_schema::{
    CatalogDefinition, DirectionFiles, EmbeddedMigration, EmbeddedMigrations, Error, ExecutionMode, MigrationCatalog,
    MigrationCodeResult, MigrationDefinition, ReleaseDefinition, ReleaseMatch, ReleaseName, Runner, Satisfies, SqlFile,
    async_trait,
};
use sqlx_schema_example::{CATALOG_DEFINITION, ExampleVerificationHooks};
use squash_support::MigrationsCopy;
use support::{TestDatabase, TestServer};

/// Run every check of `catalog` on a server started for this call.
async fn verify(
    catalog: MigrationCatalog,
    hooks: Arc<dyn VerificationHooks>,
    options: VerificationOptions,
) -> VerificationReport {
    let server = TestServer::start().await;
    let options = server.verification_options(options).await;
    let verifier = Verifier::builder(Arc::new(catalog), server.scratch_source())
        .hooks(hooks)
        .options(options)
        .start()
        .await
        .unwrap();
    let report = verifier.run().await;
    verifier.shutdown().await.unwrap();
    report.unwrap()
}

/// The failure messages of checks whose name contains `name_part`.
fn failures_named(report: &VerificationReport, name_part: &str) -> Vec<String> {
    report
        .failures()
        .filter(|check| check.name.contains(name_part))
        .map(|check| match &check.outcome {
            CheckOutcome::Failed(message) => format!("{}: {message}", check.name),
            _ => unreachable!(),
        })
        .collect()
}

/// Squash the development migrations, recording what they replaced with their ids.
fn request_r4() -> SquashRequest {
    SquashRequest { record: RecordKind::HashAndIds }
}

#[tokio::test]
async fn example_catalog_passes_every_check_including_crash_checks() {
    let options = VerificationOptions { crash_checks: true, ..VerificationOptions::default() };
    let report =
        verify(MigrationCatalog::build(CATALOG_DEFINITION).unwrap(), Arc::new(ExampleVerificationHooks), options).await;
    assert!(!report.has_failures(), "{report}");
    assert!(
        report
            .checks()
            .iter()
            .any(|check| check.name.contains("crash 0005_normalize_names at AfterBatch(1), then abort"))
    );
    assert!(report.checks().iter().any(|check| check.name.contains("upgrade R1p3 -> R3: same schema and data")));
}

// ----- a tiny schema for broken catalogs ------------------------------------

const fn sql(file_name: &'static str, sql: &'static str) -> SqlFile {
    SqlFile { file_name, sql }
}

const fn sql_migration(id: &'static str, up: &'static [SqlFile], down: &'static [SqlFile]) -> EmbeddedMigration {
    EmbeddedMigration {
        id,
        up: DirectionFiles { pre: up, post: &[], abort: None },
        down: DirectionFiles { pre: down, post: &[], abort: None },
        depends_on: &[],
        copy_of: None,
    }
}

const CREATE_ITEMS: EmbeddedMigration = sql_migration(
    "base_create_items",
    &[sql("up.pre.sql", "CREATE TABLE item (rid uuid PRIMARY KEY DEFAULT uuidv7(), code text NOT NULL);")],
    &[sql("down.pre.sql", "DROP TABLE item;")],
);
const LOWERCASE_CODES: &[SqlFile] = &[sql("up.pre.sql", "UPDATE item SET code = lower(code);")];
const UPPERCASE_CODES: &[SqlFile] = &[sql("up.pre.sql", "UPDATE item SET code = upper(code);")];

/// Seeds items with mixed-case codes; optionally treats `item` as sealed.
struct ItemHooks {
    item_is_sealed: bool,
}

#[async_trait]
impl VerificationHooks for ItemHooks {
    async fn seed(&self, connection: &mut PgConnection, release: ReleaseName) -> MigrationCodeResult {
        if release.as_str() == "R1" {
            sqlx_schema::sqlx::query("INSERT INTO item (code) VALUES ('Alpha'), ('beta'), ('GAMMA')")
                .execute(connection)
                .await?;
        }
        Ok(())
    }

    fn sealed_tables(&self) -> &'static [&'static str] {
        if self.item_is_sealed { &["item"] } else { &[] }
    }
}

/// Crash checks run while each release is built, on a copy of the database
/// right before the migration. A migration after one that fails, or in a
/// release whose parent failed, gets a warning instead.
#[tokio::test]
async fn crash_checks_after_a_migration_that_fails_are_skipped_with_a_warning() {
    static MIGRATIONS: &[EmbeddedMigration] = &[
        CREATE_ITEMS,
        sql_migration("r1_lowercase_codes", LOWERCASE_CODES, &[]),
        sql_migration("r1_broken", &[sql("up.pre.sql", "UPDATE no_such_table SET code = 'x';")], &[]),
        sql_migration("r1_uppercase_codes", UPPERCASE_CODES, &[]),
        sql_migration("r2_lowercase_codes", LOWERCASE_CODES, &[]),
    ];
    static RELEASE_TREE: &[ReleaseDefinition] = &[
        ReleaseDefinition::released(
            "R1",
            None,
            &["base_create_items", "r1_lowercase_codes", "r1_broken", "r1_uppercase_codes"],
        ),
        ReleaseDefinition::released("R2", Some("R1"), &["r2_lowercase_codes"]),
        ReleaseDefinition::development("R2", &[]),
    ];
    const PHASED: ExecutionMode = ExecutionMode::Phased { resumable: true, abortable: false };
    static DEFINITIONS: &[MigrationDefinition] = &[
        MigrationDefinition { up: PHASED, ..MigrationDefinition::defaults("r1_lowercase_codes") },
        MigrationDefinition { up: PHASED, ..MigrationDefinition::defaults("r1_uppercase_codes") },
        MigrationDefinition { up: PHASED, ..MigrationDefinition::defaults("r2_lowercase_codes") },
    ];
    let catalog = MigrationCatalog::build(CatalogDefinition {
        embedded: EmbeddedMigrations {
            source: None,
            migrations: MIGRATIONS,
            releases: RELEASE_TREE,
            satisfies: &[],
            released_checksums: None,
            squashed: &[],
        },
        migration_definitions: DEFINITIONS,
    })
    .unwrap();

    let options = VerificationOptions { crash_checks: true, ..VerificationOptions::default() };
    let report = verify(catalog, Arc::new(ItemHooks { item_is_sealed: false }), options).await;
    let outcome = |name: &str| -> Vec<String> {
        report
            .checks()
            .iter()
            .filter(|check| check.name == name)
            .map(|check| match &check.outcome {
                CheckOutcome::Warning(message) | CheckOutcome::Failed(message) => message.clone(),
                other => format!("{other:?}"),
            })
            .collect()
    };
    assert!(
        report.checks().iter().any(|check| check.name.starts_with("crash r1_lowercase_codes at ")),
        "the migration before the failing one is crash-checked: {report}"
    );
    assert!(failures_named(&report, "crash r1_lowercase_codes").is_empty(), "{report}");
    assert_eq!(outcome("crash r1_uppercase_codes"), ["skipped because its release could not be built up to it"]);
    assert_eq!(outcome("crash r2_lowercase_codes"), ["skipped because its release could not be built"]);
    assert!(!report.checks().iter().any(|check| check.name.starts_with("crash r1_uppercase_codes at ")));
}

#[tokio::test]
async fn detects_a_backport_that_does_not_commute_with_the_main_line() {
    static MIGRATIONS: &[EmbeddedMigration] = &[
        CREATE_ITEMS,
        sql_migration("r1p1_lowercase_codes", LOWERCASE_CODES, &[]),
        sql_migration("r2_uppercase_codes", UPPERCASE_CODES, &[]),
        sql_migration("r2p1_lowercase_codes", LOWERCASE_CODES, &[]),
    ];
    static RELEASE_TREE: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["base_create_items"]),
        ReleaseDefinition::released("R2", Some("R1"), &["r2_uppercase_codes"]),
        ReleaseDefinition::released("R1p1", Some("R1"), &["r1p1_lowercase_codes"]),
        ReleaseDefinition::released("R2p1", Some("R2"), &["r2p1_lowercase_codes"]),
        ReleaseDefinition::development("R2p1", &[]),
    ];
    static LINKS: &[Satisfies] =
        &[Satisfies { applied_migration: "r1p1_lowercase_codes", makes_unnecessary: "r2p1_lowercase_codes" }];
    let catalog = MigrationCatalog::build(CatalogDefinition {
        embedded: EmbeddedMigrations {
            source: None,
            migrations: MIGRATIONS,
            releases: RELEASE_TREE,
            satisfies: LINKS,
            released_checksums: None,
            squashed: &[],
        },
        migration_definitions: &[],
    })
    .unwrap();

    let report = verify(catalog, Arc::new(ItemHooks { item_is_sealed: false }), VerificationOptions::default()).await;
    // Via R1p1 the codes end up uppercase (lower, then upper); along R2p1 lowercase.
    let failures = failures_named(&report, "upgrade R1p1 -> R2p1: same schema and data");
    assert_eq!(failures.len(), 1, "{report}");
    assert!(failures[0].contains("data of public.item differs"), "{}", failures[0]);
}

#[tokio::test]
async fn detects_new_row_versions_in_a_sealed_table_that_were_not_declared() {
    static MIGRATIONS: &[EmbeddedMigration] =
        &[CREATE_ITEMS, sql_migration("r2_touch_items", &[sql("up.pre.sql", "UPDATE item SET code = code;")], &[])];
    static RELEASE_TREE: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["base_create_items"]),
        ReleaseDefinition::released("R2", Some("R1"), &["r2_touch_items"]),
        ReleaseDefinition::development("R2", &[]),
    ];
    let undeclared = MigrationCatalog::build(CatalogDefinition {
        embedded: EmbeddedMigrations {
            source: None,
            migrations: MIGRATIONS,
            releases: RELEASE_TREE,
            satisfies: &[],
            released_checksums: None,
            squashed: &[],
        },
        migration_definitions: &[],
    })
    .unwrap();
    let report = verify(undeclared, Arc::new(ItemHooks { item_is_sealed: true }), VerificationOptions::default()).await;
    let failures = failures_named(&report, "xmin declarations of r2_touch_items");
    assert!(!failures.is_empty(), "{report}");
    assert!(failures[0].contains("without listing them in tables_receiving_new_xmin"));

    // Declaring the table makes the same migration pass.
    static DECLARED: &[MigrationDefinition] = &[MigrationDefinition {
        tables_receiving_new_xmin: &["item"],
        ..MigrationDefinition::defaults("r2_touch_items")
    }];
    let declared = MigrationCatalog::build(CatalogDefinition {
        embedded: EmbeddedMigrations {
            source: None,
            migrations: MIGRATIONS,
            releases: RELEASE_TREE,
            satisfies: &[],
            released_checksums: None,
            squashed: &[],
        },
        migration_definitions: DECLARED,
    })
    .unwrap();
    let report = verify(declared, Arc::new(ItemHooks { item_is_sealed: true }), VerificationOptions::default()).await;
    assert!(!report.has_failures(), "{report}");
}

#[tokio::test]
async fn detects_a_down_step_that_does_not_restore_the_schema() {
    static MIGRATIONS: &[EmbeddedMigration] = &[
        CREATE_ITEMS,
        sql_migration(
            "r2_add_label",
            &[sql(
                "up.pre.sql",
                "ALTER TABLE item ADD COLUMN label text; CREATE INDEX item_label_index ON item (label);",
            )],
            &[sql("down.pre.sql", "DROP INDEX item_label_index;")], // forgets the column
        ),
    ];
    static RELEASE_TREE: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["base_create_items"]),
        ReleaseDefinition::released("R2", Some("R1"), &["r2_add_label"]),
        ReleaseDefinition::development("R2", &[]),
    ];
    let catalog = MigrationCatalog::build(CatalogDefinition {
        embedded: EmbeddedMigrations {
            source: None,
            migrations: MIGRATIONS,
            releases: RELEASE_TREE,
            satisfies: &[],
            released_checksums: None,
            squashed: &[],
        },
        migration_definitions: &[],
    })
    .unwrap();
    let report = verify(catalog, Arc::new(ItemHooks { item_is_sealed: false }), VerificationOptions::default()).await;
    let failures = failures_named(&report, "revert r2_add_label");
    assert_eq!(failures.len(), 1, "{report}");
    assert!(failures[0].contains("column public.item.label"), "{}", failures[0]);
}

#[tokio::test]
async fn detects_transaction_control_in_a_migration_file() {
    static MIGRATIONS: &[EmbeddedMigration] = &[
        CREATE_ITEMS,
        sql_migration(
            "r2_add_label",
            &[sql("up.pre.sql", "ALTER TABLE item ADD COLUMN label text;\nCOMMIT;\nUPDATE item SET label = code;")],
            &[sql("down.pre.sql", "BEGIN;\nALTER TABLE item DROP COLUMN label;")],
        ),
    ];
    static RELEASE_TREE: &[ReleaseDefinition] = &[
        ReleaseDefinition::released("R1", None, &["base_create_items"]),
        ReleaseDefinition::released("R2", Some("R1"), &["r2_add_label"]),
        ReleaseDefinition::development("R2", &[]),
    ];
    let catalog = MigrationCatalog::build(CatalogDefinition {
        embedded: EmbeddedMigrations {
            source: None,
            migrations: MIGRATIONS,
            releases: RELEASE_TREE,
            satisfies: &[],
            released_checksums: None,
            squashed: &[],
        },
        migration_definitions: &[],
    })
    .unwrap();
    let report = verify(catalog, Arc::new(ItemHooks { item_is_sealed: false }), VerificationOptions::default()).await;
    let failures = failures_named(&report, "no migration file controls transactions");
    assert_eq!(failures.len(), 1, "{report}");
    for expected in ["r2_add_label/up.pre.sql:2", "r2_add_label/down.pre.sql:1"] {
        assert!(failures[0].contains(expected), "{expected} in {}", failures[0]);
    }
}

// ----- squash and stamp ------------------------------------------------------

/// A verifier for `catalog` on `server`, with default options.
async fn start_verifier(catalog: Arc<MigrationCatalog>, server: &TestServer) -> Verifier {
    Verifier::builder(catalog, server.scratch_source())
        .hooks(Arc::new(ExampleVerificationHooks))
        .options(server.verification_options(VerificationOptions::default()).await)
        .start()
        .await
        .unwrap()
}

/// Verify a proposal as `squash propose` and `squash accept` do.
async fn verify_proposal(proposal: &SquashProposal, catalog: &Arc<MigrationCatalog>) -> VerificationReport {
    let squash = proposal.executable(catalog).unwrap();
    let server = TestServer::start().await;
    let verifier = start_verifier(catalog.clone(), &server).await;
    let report = verifier.verify_squash(&squash).await.unwrap();
    verifier.shutdown().await.unwrap();
    report
}

/// Propose, verify and accept a squash of the example's development
/// migrations in `copy`, recorded as `record`; the catalog rebuilt from it.
async fn accepted_squash(copy: &MigrationsCopy, record: RecordKind) -> Arc<MigrationCatalog> {
    let example = sqlx_schema_example::catalog().unwrap();
    let (mut proposal, draft) = SquashProposal::create(&example, copy.layout(), &SquashRequest { record }).unwrap();
    assert!(
        matches!(&draft.migrations[..], [DraftMigration::Merged { source_migrations, .. }] if source_migrations.len() == 2),
        "{:?}",
        draft.migrations
    );
    let report = verify_proposal(&proposal, &example).await;
    assert!(!report.has_failures(), "{report}");
    proposal.record_verification(&report).unwrap();
    let proposal = SquashProposal::read(copy.layout()).unwrap();
    assert!(proposal.file().verification.as_ref().is_some_and(|verification| verification.passed));

    let verified = proposal.executable(&example).unwrap();
    let accepted = proposal.accept(&example, &VerifiedSquash { executable: verified, report }).unwrap();
    assert_eq!(accepted.added_migrations, ["0010_squashed"]);
    assert_eq!(accepted.removed_migrations, ["0010_add_phone", "0011_phone_index"]);
    assert!(!copy.proposals_folder().exists());
    assert!(!copy.development_folder().join("0010_add_phone").exists());
    assert!(copy.development_folder().join("0010_squashed/up.pre.sql").is_file());
    let settings = copy.settings_text();
    assert!(settings.contains("# A fix released on the R1 line after R2 shipped."), "comments are kept:\n{settings}");
    // The catalog the application has once it is rebuilt from the new files.
    Arc::new(copy.catalog())
}

#[tokio::test]
async fn a_database_that_ran_the_squashed_migrations_is_recognised() {
    let copy = MigrationsCopy::new("verification_squash_accept");
    // A lab database that ran the development migrations, and one at R3.
    let server = TestServer::start().await;
    let lab = server.create_database("verification_squash_lab").await;
    lab.runner().upgrade().await.unwrap();
    let release_3 = server.create_database("verification_squash_release_3").await;
    release_3.runner().upgrade_to("R3").await.unwrap();

    let after = accepted_squash(&copy, RecordKind::HashAndIds).await;
    let development = after.tree().development();
    let runner = |database: &TestDatabase| Runner::builder(after.clone(), database.connect_options()).build().unwrap();

    let status = runner(&lab).status().await.unwrap();
    assert_eq!(status.release, ReleaseMatch::Exactly(development), "{status}");
    assert_eq!(status.recognised_squashes[0].migration.as_str(), "0010_squashed");
    assert!(status.to_string().contains("squashed:  0010_squashed stands for 0010_add_phone, 0011_phone_index"));
    // Nothing to run; the next change records the squash in the state tables.
    assert!(runner(&lab).upgrade().await.unwrap().migrations.is_empty());
    assert_eq!(lab.count("SELECT count(*) FROM migration_state WHERE migration_id = '0010_add_phone'").await, 0);
    assert_eq!(lab.count("SELECT count(*) FROM migration_state WHERE migration_id = '0010_squashed'").await, 1);
    assert!(runner(&lab).status().await.unwrap().recognised_squashes.is_empty());

    // The R3 database runs the squashed migration.
    let upgraded = runner(&release_3).upgrade().await.unwrap();
    assert_eq!(upgraded.migrations, [sqlx_schema::MigrationId::new("0010_squashed")]);
}

#[tokio::test]
async fn without_a_record_a_database_that_ran_the_replaced_migrations_is_stamped() {
    let copy = MigrationsCopy::new("verification_squash_stamp");
    let server = TestServer::start().await;
    let lab = server.create_database("verification_stamp_development").await;
    lab.runner().upgrade().await.unwrap();
    let release_3 = server.create_database("verification_stamp_release_3").await;
    release_3.runner().upgrade_to("R3").await.unwrap();

    let after = accepted_squash(&copy, RecordKind::None).await;
    assert!(!copy.settings_text().contains("[squashed]"), "nothing recorded");
    let runner = |database: &TestDatabase| Runner::builder(after.clone(), database.connect_options()).build().unwrap();
    let lab_runner = runner(&lab);
    assert!(matches!(lab_runner.status().await.unwrap().release, ReleaseMatch::HasUnknownMigrations(_)));

    let verifier = start_verifier(after.clone(), &server).await;
    verifier.stamp(&lab_runner, "development").await.unwrap();
    let refused = verifier.stamp(&runner(&release_3), "development").await;
    let unknown = verifier.stamp(&lab_runner, "R9").await;
    verifier.shutdown().await.unwrap();
    assert!(matches!(unknown, Err(Error::Plan(sqlx_schema::PlanError::UnknownRelease(_)))), "{unknown:?}");
    assert_eq!(lab_runner.status().await.unwrap().release, ReleaseMatch::Exactly(after.tree().development()));
    assert!(
        matches!(refused, Err(Error::SchemaDiffers { ref comparison, .. }) if !comparison.is_identical()),
        "{refused:?}"
    );
}

#[tokio::test]
async fn edited_squash_proposal_that_changes_the_schema_is_not_accepted() {
    let example = sqlx_schema_example::catalog().unwrap();
    let copy = MigrationsCopy::new("verification_squash_edited");
    let (proposal, _) = SquashProposal::create(&example, copy.layout(), &request_r4()).unwrap();
    let settings_before = copy.settings_text();

    // The developer "simplifies" the merged SQL and loses the index.
    let up = proposal.directory().join("0010_squashed").join("up.pre.sql");
    let edited = fs::read_to_string(&up).unwrap().replace("CREATE INDEX person_phone_index ON person (phone);", "");
    fs::write(&up, edited).unwrap();

    let mut proposal = SquashProposal::read(copy.layout()).unwrap();
    let report = verify_proposal(&proposal, &example).await;
    let failures = failures_named(&report, "squash draft gives the same schema");
    assert_eq!(failures.len(), 1, "{report}");
    assert!(failures[0].contains("person_phone_index"), "{}", failures[0]);
    proposal.record_verification(&report).unwrap();

    let proposal = SquashProposal::read(copy.layout()).unwrap();
    let verified = proposal.executable(&example).unwrap();
    let refused = proposal.accept(&example, &VerifiedSquash { executable: verified.clone(), report: report.clone() });
    assert!(matches!(refused, Err(Error::NotAllowed(ref message)) if message.contains("failed verification")));
    assert_eq!(copy.settings_text(), settings_before, "nothing changed");
    assert!(copy.development_folder().join("0010_add_phone").exists());
    let recorded = SquashProposal::read(copy.layout()).unwrap().file().verification.clone().unwrap();
    // The down file now drops an index the edited up never created, so the revert check fails too.
    assert!(!recorded.passed, "{recorded:?}");
    assert!(recorded.failures[0].contains("schema differs: index public.person_phone_index"), "{recorded:?}");
    assert!(recorded.failures[1].starts_with("squash draft reverts to the base release schema"), "{recorded:?}");
}

#[test]
fn failed_squash_accept_changes_nothing() {
    let example = sqlx_schema_example::catalog().unwrap();
    let copy = MigrationsCopy::new("verification_squash_rollback");
    let (proposal, _) = SquashProposal::create(&example, copy.layout(), &request_r4()).unwrap();
    let verified = proposal.executable(&example).unwrap();
    let settings_before = copy.settings_text();
    // A file where accept wants to move the merged-away migrations makes it
    // fail after the merged migration was already moved into place.
    fs::write(proposal.directory().join(".replaced"), "in the way").unwrap();

    let attempt = SquashProposal::read(copy.layout()).unwrap();
    let error = attempt
        .accept(&example, &VerifiedSquash { executable: verified.clone(), report: VerificationReport::default() })
        .unwrap_err()
        .to_string();
    assert!(error.contains("failed") && error.ends_with("nothing was changed"), "{error}");
    assert_eq!(copy.settings_text(), settings_before);
    assert!(!copy.development_folder().join("0010_squashed").exists());
    assert!(proposal.directory().join("0010_squashed/up.pre.sql").exists());
    assert!(
        copy.development_folder().join("0010_add_phone").exists()
            && copy.development_folder().join("0011_phone_index").exists()
    );

    // With the obstacle gone, the same proposal is accepted.
    fs::remove_file(proposal.directory().join(".replaced")).unwrap();
    let retry = SquashProposal::read(copy.layout()).unwrap();
    let accepted = retry
        .accept(&example, &VerifiedSquash { executable: verified.clone(), report: VerificationReport::default() })
        .unwrap();
    assert_eq!(accepted.leftover, None);
    assert!(
        copy.development_folder().join("0010_squashed").exists()
            && !copy.development_folder().join("0010_add_phone").exists()
    );
}

#[test]
fn squash_refuses_a_migrations_directory_that_differs_from_the_build() {
    let example = sqlx_schema_example::catalog().unwrap();
    let copy = MigrationsCopy::new("verification_squash_source");
    // A development migration pulled in but not built yet.
    let fax = copy.development_folder().join("0012_add_fax");
    fs::create_dir(&fax).unwrap();
    fs::write(fax.join("up.pre.sql"), "ALTER TABLE person ADD COLUMN fax text;\n").unwrap();

    let error = SquashProposal::create(&example, copy.layout(), &request_r4()).unwrap_err().to_string();
    assert!(
        error.contains("differ from this build (the development migrations differ); rebuild and run again"),
        "{error}"
    );
    assert!(!copy.proposals_folder().exists());
}

#[test]
fn squash_proposal_is_refused_once_development_changed() {
    let example = sqlx_schema_example::catalog().unwrap();
    let copy = MigrationsCopy::new("verification_squash_stale");
    let (proposal, _) = SquashProposal::create(&example, copy.layout(), &request_r4()).unwrap();

    // Someone edits a development migration after the proposal was made.
    let edited = copy.development_folder().join("0011_phone_index").join("up.pre.sql");
    fs::write(&edited, "CREATE INDEX person_phone_index ON person (phone, rid);\n").unwrap();
    let refused = proposal.executable(&copy.catalog());
    assert!(
        matches!(refused, Err(Error::NotAllowed(ref message)) if message.contains("out of date") && message.contains("0011_phone_index")),
        "{refused:?}"
    );
}

#[test]
fn squash_proposal_directory_must_match_its_file() {
    let example = sqlx_schema_example::catalog().unwrap();
    let copy = MigrationsCopy::new("verification_squash_layout");
    let (proposal, _) = SquashProposal::create(&example, copy.layout(), &request_r4()).unwrap();
    let directory = proposal.directory();
    fs::create_dir(directory.join("0011_extra")).unwrap();
    fs::write(directory.join("0011_extra").join("up.pre.sql"), "SELECT 1;\n").unwrap();
    fs::write(directory.join("0010_squashed").join("up.abort.sql"), "SELECT 1;\n").unwrap();
    fs::rename(directory.join("0010_squashed").join("down.pre.sql"), directory.join("0010_squashed").join("down.sql"))
        .unwrap();

    let refused = proposal.executable(&example).unwrap_err().to_string();
    assert!(refused.contains("`0011_extra` is not a merged migration listed in squash.toml"), "{refused}");
    // The file layout is checked before the files are read.
    fs::remove_dir_all(directory.join("0011_extra")).unwrap();
    let refused = proposal.executable(&example).unwrap_err().to_string();
    assert!(refused.contains("invalid migration file name `down.sql`"), "{refused}");
    fs::remove_file(directory.join("0010_squashed").join("down.sql")).unwrap();
    let refused = proposal.executable(&example).unwrap_err().to_string();
    assert!(refused.contains("has up.abort.sql, but merged migrations are not abortable"), "{refused}");

    SquashProposal::reject(copy.layout()).unwrap();
    assert!(!copy.proposals_folder().exists());
    let missing = SquashProposal::reject(copy.layout()).unwrap_err().to_string();
    assert!(missing.starts_with("no squash proposal"), "{missing}");
}

/// Scratch databases left by a killed run (a UUIDv7 older than a day in the
/// name) are dropped when the next verifier starts on the server; recent
/// ones, possibly of a run in progress elsewhere, are kept.
#[tokio::test]
async fn a_starting_scratch_server_drops_leftovers_of_old_runs() {
    use sqlx_schema::sqlx::Connection;
    use sqlx_schema::verify::ScratchServer;

    let server = TestServer::start().await;
    let run_name = |age: std::time::Duration| {
        let created = std::time::SystemTime::now() - age;
        let since_epoch = created.duration_since(std::time::UNIX_EPOCH).unwrap();
        let timestamp = uuid::Timestamp::from_unix(uuid::NoContext, since_epoch.as_secs(), since_epoch.subsec_nanos());
        format!("migration_verify_{}_1", uuid::Uuid::new_v7(timestamp).simple())
    };
    let old = run_name(std::time::Duration::from_secs(2 * 24 * 60 * 60));
    let recent = run_name(std::time::Duration::from_secs(60));
    let database_exists = async |name: &str| {
        let mut connection = PgConnection::connect_with(&server.administration()).await.unwrap();
        let exists: bool =
            sqlx_schema::sqlx::query_scalar("SELECT EXISTS (SELECT FROM pg_database WHERE datname = $1)")
                .bind(name)
                .fetch_one(&mut connection)
                .await
                .unwrap();
        connection.close().await.unwrap();
        exists
    };
    let mut connection = PgConnection::connect_with(&server.administration()).await.unwrap();
    for name in [&old, &recent] {
        sqlx_schema::sqlx::raw_sql(sqlx_schema::sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
            .execute(&mut connection)
            .await
            .unwrap();
    }
    connection.close().await.unwrap();

    let scratch = ScratchServer::start(server.scratch_source()).await.unwrap();
    assert!(!database_exists(&old).await, "{old} was not dropped");
    assert!(database_exists(&recent).await, "{recent} was dropped");
    scratch.shutdown().await.unwrap();

    let mut connection = PgConnection::connect_with(&server.administration()).await.unwrap();
    sqlx_schema::sqlx::raw_sql(sqlx_schema::sqlx::AssertSqlSafe(format!("DROP DATABASE \"{recent}\"")))
        .execute(&mut connection)
        .await
        .unwrap();
    connection.close().await.unwrap();
}

/// Run `sql` in `database`.
async fn execute_in(database: &TestDatabase, sql: &str) {
    let mut connection = database.connect().await;
    sqlx_schema::sqlx::raw_sql(sqlx_schema::sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(&mut connection)
        .await
        .unwrap();
    database.close(connection).await;
}

/// The schema snapshot covers domains and their constraints, row-level
/// security, policies and empty schemas.
#[tokio::test]
async fn schema_comparison_sees_domains_row_security_policies_and_empty_schemas() {
    use sqlx_schema::verify::SchemaSnapshot;

    let server = TestServer::start().await;
    let first = server.create_database("verification_schema_first").await;
    let second = server.create_database("verification_schema_second").await;
    execute_in(
        &first,
        "CREATE DOMAIN positive AS int NOT NULL CONSTRAINT positive_check CHECK (VALUE > 0);
         CREATE TABLE t (id positive);
         ALTER TABLE t ENABLE ROW LEVEL SECURITY;
         CREATE POLICY only_small ON t USING (id < 10);
         CREATE SCHEMA reports;",
    )
    .await;
    execute_in(
        &second,
        "CREATE DOMAIN positive AS int NOT NULL CONSTRAINT positive_check CHECK (VALUE >= 0);
         CREATE TABLE t (id positive);
         ALTER TABLE t ENABLE ROW LEVEL SECURITY;
         ALTER TABLE t FORCE ROW LEVEL SECURITY;
         CREATE POLICY only_small ON t USING (id < 20);",
    )
    .await;
    let capture = async |database: &TestDatabase| {
        let mut connection = database.connect().await;
        let snapshot = SchemaSnapshot::capture(&mut connection).await.unwrap();
        database.close(connection).await;
        snapshot
    };
    let (first_schema, second_schema) = (capture(&first).await, capture(&second).await);
    assert!(first_schema.compare(&capture(&first).await).is_identical());
    let mut differing: Vec<String> =
        first_schema.compare(&second_schema).differences.into_iter().map(|difference| difference.object).collect();
    differing.sort();
    assert_eq!(
        differing,
        [
            "domain constraint public.positive.positive_check",
            "policy public.t.only_small",
            "row security public.t",
            "schema reports",
        ]
    );
}

/// Sealed table names are read like SQL: a quoted mixed-case name finds the
/// table with that case, and an unquoted one is folded to lower case.
#[tokio::test]
async fn xmin_capture_reads_sealed_table_names_like_sql() {
    use sqlx_schema::verify::XminSnapshot;

    let database = TestDatabase::create("verification_xmin_quoted").await;
    execute_in(&database, "CREATE TABLE \"Sealed\" (id int); INSERT INTO \"Sealed\" VALUES (1);").await;
    let tables = ["\"Sealed\"", "Sealed"];
    let mut connection = database.connect().await;
    let before = XminSnapshot::capture(&mut connection, &tables).await.unwrap();
    sqlx_schema::sqlx::raw_sql("UPDATE \"Sealed\" SET id = 2").execute(&mut connection).await.unwrap();
    let after = XminSnapshot::capture(&mut connection, &tables).await.unwrap();
    database.close(connection).await;
    assert_eq!(before.tables_with_new_row_versions(&after), ["\"Sealed\""]);
}

#[test]
fn squash_accept_refuses_files_edited_after_verification() {
    let example = sqlx_schema_example::catalog().unwrap();
    let copy = MigrationsCopy::new("verification_squash_edited_while_verified");
    let (proposal, _) = SquashProposal::create(&example, copy.layout(), &request_r4()).unwrap();
    let verified = proposal.executable(&example).unwrap();
    let settings_before = copy.settings_text();
    // Edited (by hand or an editor's autosave) while verification ran.
    fs::write(proposal.directory().join("0010_squashed/up.pre.sql"), "ALTER TABLE person ADD COLUMN phone text;\n")
        .unwrap();

    let error = proposal
        .accept(&example, &VerifiedSquash { executable: verified.clone(), report: VerificationReport::default() })
        .unwrap_err()
        .to_string();
    assert!(error.contains("changed while it was verified (0010_squashed)"), "{error}");
    assert_eq!(copy.settings_text(), settings_before, "nothing changed");
    assert!(copy.development_folder().join("0010_add_phone").exists());
}

#[test]
fn squash_proposal_is_out_of_date_when_a_source_gets_a_satisfies_link() {
    use sqlx_schema::dependencies::DependencyGraph;
    use sqlx_schema::selection::{SelectionProposal, SelectionRequest};

    let example = sqlx_schema_example::catalog().unwrap();
    let copy = MigrationsCopy::new("verification_squash_after_backport");
    SquashProposal::create(&example, copy.layout(), &request_r4()).unwrap();

    // Meanwhile 0010 is backported to the R1 line, which links it with satisfies.
    let catalog = copy.catalog();
    let graph = DependencyGraph::for_catalog(&catalog);
    let request = SelectionRequest {
        release_name: "R1p4".to_owned(),
        parent: "R1p3".to_owned(),
        migrations: vec!["0010_add_phone".to_owned()],
    };
    let (backport, _) = SelectionProposal::create(&catalog, &graph, copy.layout(), &request).unwrap();
    backport.accept(&catalog, &graph, None).unwrap();

    let rebuilt = copy.catalog();
    let error = SquashProposal::read(copy.layout()).unwrap().executable(&rebuilt).unwrap_err().to_string();
    assert!(error.contains("out of date") && error.contains("0010_add_phone can no longer be merged"), "{error}");
}
