//! Squashing the development migrations into fewer, as a reviewed proposal.
//!
//! 1. `squash propose` plans a [`SquashDraft`] (merging what can be merged),
//!    writes it as a [`SquashProposal`] under `migrations/proposals/development/`
//!    and verifies it.
//! 2. The developer reviews, and may edit, the merged SQL.
//! 3. `squash accept` reads the proposal back as an [`ExecutableSquash`],
//!    verifies again that it gives the same schema and data as the
//!    development migrations, and only then replaces them in `dev/` and
//!    records what each merged migration replaced (see [`SquashRequest`]),
//!    so databases that ran the replaced migrations are recognised.
//!    `squash reject` deletes it.
//!
//! Memory: migrations read from proposal files are turned into catalog
//! [`Migration`](crate::Migration)s, which refer to `'static` files, so
//! their text is leaked (a few kilobytes per migration, per call). That is
//! fine for the one-shot commands this is for; a long-running program should
//! not call it in a loop.

mod draft;
mod proposal;

pub(crate) use draft::numbered_files;
pub use draft::{DraftMigration, ExecutableSquash, SquashDraft};
pub use proposal::{
    AcceptedSquash, ProposedMigration, ReplacedMigration, SQUASH_FILE, SquashFile, SquashProposal, SquashRequest,
    SquashVerification, VerifiedSquash,
};
