//! Queries for issues, items, votes and PRs, re-exported here so callers write `store::foo`.
//!
//! - `credit`: who gets credit for a link and what counts as rejected; the rules the guide
//!   describes under "Credit and history".
//! - `drafts`: issues, items, votes on them, and rekeying.
//! - `pr_links`: links in open PRs, PRs closed from twix, and the PR history scan's rows.
//! - `section_prs`: section PRs opened from twix.
//!
//! Words with one meaning throughout:
//! - "Denied" is an editor's vote against a draft item or PR link (`Verdict::Denied`).
//! - "Rejected" is a proposed link that isn't in any kept item and whose PR isn't open (merged
//!   ones included).
//! - "Dropped" is an item left out of its published issue (`items.dropped`).
//! - "Not accepted" is the standard reply an editor posts when closing a PR from twix
//!   (`close_pr::Kind::NotAccepted`).

mod credit;
#[cfg(test)]
mod db_tests;
mod drafts;
mod pr_links;
mod section_prs;

use anyhow::Result;
use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};

pub use credit::*;
pub use drafts::*;
pub use pr_links::*;
pub use section_prs::*;

use crate::db::text_enum;

text_enum! {
    /// An editor's vote on a draft item or PR link.
    pub enum Verdict {
        Accepted => "accepted",
        Denied => "denied",
    }
}

text_enum! {
    /// A PR's state as stored, in GitHub GraphQL's spelling.
    pub enum PrState {
        Open => "OPEN",
        Merged => "MERGED",
        Closed => "CLOSED",
    }
}

pub type Conn = AsyncPgConnection;

/// A UNIQUE constraint failed, e.g. a concurrent request added the same link first.
pub fn is_unique_violation(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref(),
        Some(diesel::result::Error::DatabaseError(
            diesel::result::DatabaseErrorKind::UniqueViolation,
            _
        ))
    )
}

/// The database's clock, which stamps `created_at`; comparing against it avoids app clock skew.
pub async fn db_now(conn: &mut Conn) -> Result<chrono::DateTime<chrono::Utc>> {
    Ok(diesel::select(diesel::dsl::now)
        .get_result::<std::time::SystemTime>(conn)
        .await?
        .into())
}

pub async fn app_state_get(conn: &mut Conn, key: &str) -> Result<Option<String>> {
    use crate::schema::app_state::dsl as a;
    Ok(a::app_state
        .find(key)
        .select(a::value)
        .first(conn)
        .await
        .optional()?)
}

pub async fn app_state_set(conn: &mut Conn, key: &str, value: &str) -> Result<()> {
    use crate::schema::app_state::dsl as a;
    diesel::insert_into(a::app_state)
        .values((a::key.eq(key), a::value.eq(value)))
        .on_conflict(a::key)
        .do_update()
        .set(a::value.eq(value))
        .execute(conn)
        .await?;
    Ok(())
}
