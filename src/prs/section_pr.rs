//! Opens or updates the PR that sets the draft's community section to the export, as the
//! editor. `open` only talks to GitHub, never the DB, so tests run it against a mock.
//!
//! The branch is rebuilt from the default branch every time as one commit by the editor with
//! the final section. Like `tools/submerge` in the TWIR repo, that commit also has the open
//! contributor PRs it takes links from as parents, so their own commits come along and GitHub
//! marks them merged once the section PR merges. Until the GitHub App may write to the TWIR
//! repo, the branch goes to the editor's fork instead and the editor opens the PR on GitHub.

mod handlers;
mod open;
mod plan;
mod snapshot;
#[cfg(test)]
mod tests;

pub use handlers::*;
pub use snapshot::*;
