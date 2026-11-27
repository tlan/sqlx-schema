//! Squashing the development migrations into a new release, as a reviewed
//! proposal.
//!
//! 1. `squash propose` plans a [`SquashDraft`] (merging what can be merged),
//!    writes it as a [`SquashProposal`] under `migrations/proposals/<release>/`
//!    and verifies it.
//! 2. The developer reviews, and may edit, the merged SQL.
//! 3. `squash accept` reads the proposal back as an [`ExecutableSquash`],
//!    verifies again that it gives the same schema and data as the
//!    development migrations, and only then moves it into `migrations/`
//!    and cuts the release in `releases.toml`. `squash reject` deletes it.

mod draft;
mod proposal;

pub(crate) use draft::leak_loaded_migration;
pub use draft::{DraftMigration, ExecutableSquash, SquashDraft, SquashPlanner};
pub(crate) use proposal::check_release_name;
pub use proposal::{
    AcceptedSquash, PROPOSAL_FILE, ProposalFile, ProposalVerification, ProposedMigration, ReplacedMigration,
    SquashProposal,
};
