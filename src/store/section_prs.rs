//! Section PRs: the PR an editor opens from twix to set an issue's community section, and the
//! contributor proposals its commits are replayed from.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use diesel::{
    prelude::*,
    sql_types::{Array, Int4, Nullable, Text, Timestamptz},
};
use diesel_async::{AsyncConnection, RunQueryDsl};

use super::{Conn, PrState};
use crate::schema::section_prs;

#[derive(Debug, Clone, QueryableByName)]
pub struct SectionPr {
    #[diesel(sql_type = Int4)]
    pub pr_number: i32,
    /// The commit last pushed to the PR's branch.
    #[diesel(sql_type = Text)]
    pub head_sha: String,
    #[diesel(sql_type = Text)]
    pub opened_by: String,
    #[diesel(sql_type = Text)]
    pub updated_by: String,
    #[diesel(sql_type = Timestamptz)]
    pub opened_at: chrono::DateTime<chrono::Utc>,
    #[diesel(sql_type = Timestamptz)]
    pub updated_at: chrono::DateTime<chrono::Utc>,
    #[diesel(sql_type = Text)]
    pub state: PrState,
}

impl SectionPr {
    /// Votes would no longer match what the PR contains; closing it unmerged reopens them.
    pub fn locks_voting(&self) -> bool {
        self.state != PrState::Closed
    }
}

pub async fn section_pr(conn: &mut Conn, issue_id: i32) -> Result<Option<SectionPr>> {
    Ok(diesel::sql_query(
        "SELECT s.pr_number, s.head_sha, o.github_login AS opened_by, u.github_login AS updated_by,
                s.opened_at, s.updated_at, s.state
         FROM section_prs s
         JOIN users o ON o.id = s.opened_by
         JOIN users u ON u.id = s.updated_by
         WHERE s.issue_id = $1
         ORDER BY s.opened_at DESC, s.id DESC
         LIMIT 1",
    )
    .bind::<Int4, _>(issue_id)
    .get_result(conn)
    .await
    .optional()?)
}

pub async fn is_section_pr(conn: &mut Conn, pr_number: i32) -> Result<bool> {
    Ok(diesel::select(diesel::dsl::exists(
        section_prs::table.filter(section_prs::pr_number.eq(pr_number)),
    ))
    .get_result(conn)
    .await?)
}

/// Section PRs whose state can still change: open ones, and closed ones that may be reopened.
pub async fn unmerged_section_prs(conn: &mut Conn) -> Result<Vec<(i32, PrState)>> {
    Ok(section_prs::table
        .filter(section_prs::state.ne(PrState::Merged))
        .select((section_prs::pr_number, section_prs::state))
        .load(conn)
        .await?)
}

pub async fn set_section_pr_state(conn: &mut Conn, pr_number: i32, state: PrState) -> Result<()> {
    diesel::update(section_prs::table.filter(section_prs::pr_number.eq(pr_number)))
        .set(section_prs::state.eq(state))
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn section_pr_numbers(conn: &mut Conn) -> Result<HashSet<i32>> {
    Ok(section_prs::table
        .select(section_prs::pr_number)
        .load::<i32>(conn)
        .await?
        .into_iter()
        .collect())
}

/// The earliest contributor proposal of a link, from the PR history or an open-PR sync.
#[derive(Debug, Clone, QueryableByName)]
pub struct Proposal {
    #[diesel(sql_type = Text)]
    pub url_key: String,
    #[diesel(sql_type = Text)]
    pub login: String,
    /// The commit that added it; None for rows stored before commits were recorded.
    #[diesel(sql_type = Nullable<Text>)]
    pub commit_oid: Option<String>,
    #[diesel(sql_type = Int4)]
    pub pr_number: i32,
    #[diesel(sql_type = Timestamptz)]
    pub at: chrono::DateTime<chrono::Utc>,
}

/// Per url_key, the first PR that proposed it. Bulk rows are editors, not contributors.
pub async fn first_proposals(
    conn: &mut Conn,
    keys: &[String],
) -> Result<HashMap<String, Proposal>> {
    let rows: Vec<Proposal> = diesel::sql_query(
        "SELECT DISTINCT ON (url_key) url_key, login, commit_oid, pr_number, at FROM (
            SELECT url_key, github_login AS login, commit_oid, pr_number, pr_created_at AS at
            FROM pr_submissions WHERE NOT bulk AND url_key = ANY($1)
            UNION ALL
            SELECT url_key, pr_author, commit_oid, pr_number, pr_created_at
            FROM pr_links WHERE url_key = ANY($1)
         ) p
         WHERE pr_number NOT IN (SELECT pr_number FROM section_prs)
         ORDER BY url_key, at, pr_number, commit_oid IS NULL",
    )
    .bind::<Array<Text>, _>(keys)
    .load(conn)
    .await?;
    Ok(rows.into_iter().map(|p| (p.url_key.clone(), p)).collect())
}

pub struct NewSectionPr<'a> {
    pub issue_id: i32,
    pub pr_number: i32,
    /// Kept for the record; nothing reads it back.
    pub branch: &'a str,
    pub editor_id: i32,
    pub head_sha: &'a str,
}

/// After GitHub accepted the section PR: records it (a new PR number adds a row). Its links get
/// their approver from the PR history once it merges, like any editor's batch PR.
pub async fn record_section_pr(conn: &mut Conn, pr: &NewSectionPr<'_>) -> Result<()> {
    conn.transaction::<_, anyhow::Error, _>(async |conn| {
        diesel::sql_query(
            "INSERT INTO section_prs (issue_id, pr_number, branch, opened_by, updated_by, head_sha)
         VALUES ($1, $2, $3, $4, $4, $5)
         ON CONFLICT (pr_number) DO UPDATE SET
            branch = EXCLUDED.branch,
            updated_by = EXCLUDED.updated_by,
            updated_at = now(),
            head_sha = EXCLUDED.head_sha,
            state = 'OPEN'",
        )
        .bind::<Int4, _>(pr.issue_id)
        .bind::<Int4, _>(pr.pr_number)
        .bind::<Text, _>(pr.branch)
        .bind::<Int4, _>(pr.editor_id)
        .bind::<Text, _>(pr.head_sha)
        .execute(conn)
        .await?;
        compile_section_rows(conn, Some(pr.pr_number)).await
    })
    .await
}

/// Section PR rows in the history, for one PR or all: its author compiled the section, so every
/// row is bulk and credited to them; contributors' suggestions come from their own PRs. Runs
/// whenever rows or section PRs are stored. A scan saving at the very moment a PR is recorded
/// can miss it; the scan after its merge fixes that.
pub(super) async fn compile_section_rows(conn: &mut Conn, pr_number: Option<i32>) -> Result<()> {
    diesel::sql_query(
        "UPDATE pr_submissions p SET bulk = true, github_login = p.pr_author
         WHERE p.pr_number IN (SELECT pr_number FROM section_prs)
           AND ($1::int4 IS NULL OR p.pr_number = $1)
           AND p.pr_author <> ''
           AND (NOT p.bulk OR p.github_login <> p.pr_author)",
    )
    .bind::<Nullable<Int4>, _>(pr_number)
    .execute(conn)
    .await?;
    Ok(())
}

/// Records a section PR that an editor opened on GitHub from the branch twix pushed to their
/// fork, `owner`'s. False if it was already recorded, there's no such issue or editor, or another
/// section PR for the issue is still open.
pub async fn adopt_fork_section_pr(
    conn: &mut Conn,
    pr_number: i32,
    branch: &str,
    head_sha: &str,
    owner: &str,
    issue_number: i32,
) -> Result<bool> {
    conn.transaction::<_, anyhow::Error, _>(async |conn| {
        let added = diesel::sql_query(
            "INSERT INTO section_prs (issue_id, pr_number, branch, opened_by, updated_by, head_sha)
             SELECT i.id, $1, $2, u.id, u.id, $3 FROM issues i, users u
             WHERE i.number = $4 AND lower(u.github_login) = lower($5)
               AND NOT EXISTS (SELECT 1 FROM section_prs s
                               WHERE s.issue_id = i.id AND s.state = 'OPEN' AND s.pr_number <> $1)
             ON CONFLICT (pr_number) DO NOTHING",
        )
        .bind::<Int4, _>(pr_number)
        .bind::<Text, _>(branch)
        .bind::<Text, _>(head_sha)
        .bind::<Int4, _>(issue_number)
        .bind::<Text, _>(owner)
        .execute(conn)
        .await?;
        if added > 0 {
            compile_section_rows(conn, Some(pr_number)).await?;
        }
        Ok(added > 0)
    })
    .await
}
