//! Links proposed by open PRs and votes on them, PRs closed from twix, and the PR history
//! scan's `pr_submissions` rows.

use std::collections::HashSet;

use anyhow::Result;
use diesel::{
    dsl::{exists, not, now},
    prelude::*,
    sql_types::{Bool, Int4, Nullable, Text, Timestamptz},
    upsert::excluded,
};
use diesel_async::{AsyncConnection, RunQueryDsl};

use super::{
    Conn, PrState, Verdict,
    credit::{VOTER_COUNTS, vote_columns, voter_join},
    current_draft,
};
use crate::{
    prs::close_pr,
    schema::{pr_link_ratings, pr_links},
};

// ---------- PR submissions ----------

#[derive(Debug, Insertable)]
#[diesel(table_name = crate::schema::pr_submissions)]
pub struct NewPrSubmission {
    pub url_key: String,
    pub url: String,
    pub title: String,
    pub domain: String,
    pub github_login: String,
    pub pr_number: i32,
    pub pr_state: PrState,
    pub reason: Option<String>,
    pub pr_created_at: chrono::DateTime<chrono::Utc>,
    pub pr_author: String,
    pub merged_by: Option<String>,
    pub bulk: bool,
    pub commit_oid: Option<String>,
    pub pr_merged_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Atomically replaces the rows of the rescanned `prs` (all rows for `None`), so links a PR no
/// longer adds disappear and pages never see a half-empty table.
pub async fn replace_pr_submissions(
    conn: &mut Conn,
    prs: Option<&[i32]>,
    rows: &[NewPrSubmission],
) -> Result<()> {
    use crate::schema::pr_submissions::dsl as ps;
    conn.transaction::<_, anyhow::Error, _>(async |conn| {
        let mut delete = diesel::delete(ps::pr_submissions).into_boxed();
        if let Some(prs) = prs {
            delete = delete.filter(ps::pr_number.eq_any(prs));
        }
        delete.execute(conn).await?;
        for chunk in rows.chunks(500) {
            diesel::insert_into(ps::pr_submissions)
                .values(chunk)
                .on_conflict_do_nothing()
                .execute(conn)
                .await?;
        }
        super::section_prs::compile_section_rows(conn, None).await
    })
    .await
}

/// PR numbers of section PRs, as a subquery.
fn section_numbers() -> crate::schema::section_prs::BoxedQuery<'static, diesel::pg::Pg, Int4> {
    use crate::schema::section_prs::dsl as s;
    s::section_prs.select(s::pr_number).into_boxed()
}

// ---------- links in open PRs ----------

#[derive(Insertable)]
#[diesel(table_name = pr_links)]
pub struct NewPrLink {
    pub pr_number: i32,
    pub pr_title: String,
    pub pr_author: String,
    pub pr_created_at: chrono::DateTime<chrono::Utc>,
    pub url: String,
    pub url_key: String,
    pub domain: String,
    pub title: String,
    pub category: String,
    pub tags: String,
    pub author_github: Option<String>,
    pub draft_file: Option<String>,
    pub commit_oid: Option<String>,
}

/// `col` from the PR, unless an editor edited the link here.
fn kept(col: &str) -> diesel::expression::SqlLiteral<Text> {
    diesel::dsl::sql(&format!(
        "CASE WHEN pr_links.edited_at IS NULL THEN excluded.{col} ELSE pr_links.{col} END"
    ))
}

/// Inserts new links and refreshes known ones; a reopened PR's links become OPEN again.
pub async fn upsert_pr_links(conn: &mut Conn, rows: &[NewPrLink]) -> Result<()> {
    use pr_links::dsl as p;
    for chunk in rows.chunks(500) {
        diesel::insert_into(p::pr_links)
            .values(chunk)
            .on_conflict((p::pr_number, p::url_key))
            .do_update()
            .set((
                p::pr_title.eq(excluded(p::pr_title)),
                p::pr_state.eq(PrState::Open),
                p::url.eq(excluded(p::url)),
                // An editor's fix wins over what the PR says.
                p::title.eq(kept("title")),
                p::category.eq(kept("category")),
                p::tags.eq(kept("tags")),
                p::draft_file.eq(excluded(p::draft_file)),
                p::commit_oid.eq(excluded(p::commit_oid)),
                p::synced_at.eq(now),
            ))
            .execute(conn)
            .await?;
    }
    Ok(())
}

/// Drops links an open PR no longer adds, unless someone already voted on them.
pub async fn prune_pr_links(conn: &mut Conn, pr_number: i32, keep: &[String]) -> Result<()> {
    use pr_links::dsl as p;
    let voted = pr_link_ratings::table.filter(pr_link_ratings::pr_link_id.eq(p::id));
    diesel::delete(
        p::pr_links
            .filter(p::pr_number.eq(pr_number))
            .filter(p::pr_state.eq(PrState::Open))
            .filter(not(p::url_key.eq_any(keep)))
            .filter(not(exists(voted))),
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Removes an open PR's links and their votes: it turned out to be an editorial PR.
pub async fn drop_pr_links(conn: &mut Conn, pr_number: i32) -> Result<()> {
    use pr_links::dsl as p;
    conn.transaction::<_, anyhow::Error, _>(async |conn| {
        let ids = p::pr_links
            .filter(p::pr_number.eq(pr_number))
            .filter(p::pr_state.eq(PrState::Open))
            .select(p::id);
        diesel::delete(pr_link_ratings::table.filter(pr_link_ratings::pr_link_id.eq_any(ids)))
            .execute(conn)
            .await?;
        diesel::delete(
            p::pr_links
                .filter(p::pr_number.eq(pr_number))
                .filter(p::pr_state.eq(PrState::Open)),
        )
        .execute(conn)
        .await?;
        Ok(())
    })
    .await
}

/// Who counts as an editor for open PRs: anyone who merged a community PR, plus active
/// editors and admins here. Lowercase GitHub logins.
pub async fn editor_logins(conn: &mut Conn) -> Result<HashSet<String>> {
    #[derive(QueryableByName)]
    struct Login {
        #[diesel(sql_type = Text)]
        login: String,
    }
    let rows: Vec<Login> = diesel::sql_query(
        "SELECT DISTINCT lower(merged_by) AS login FROM pr_submissions WHERE merged_by IS NOT NULL
         UNION
         SELECT lower(github_login) FROM users
         WHERE deactivated_at IS NULL AND role IN ('editor', 'admin')",
    )
    .load(conn)
    .await?;
    Ok(rows.into_iter().map(|r| r.login).collect())
}

pub async fn open_pr_numbers(conn: &mut Conn) -> Result<Vec<i32>> {
    Ok(pr_links::table
        .filter(pr_links::pr_state.eq(PrState::Open))
        .select(pr_links::pr_number)
        .distinct()
        .load(conn)
        .await?)
}

pub async fn set_pr_state(conn: &mut Conn, pr_number: i32, state: PrState) -> Result<()> {
    diesel::update(pr_links::table.filter(pr_links::pr_number.eq(pr_number)))
        .set((pr_links::pr_state.eq(state), pr_links::synced_at.eq(now)))
        .execute(conn)
        .await?;
    Ok(())
}

/// Votes on a merged PR's links carry over to the same link, also an edited one, in an
/// unpublished issue. Votes already cast on the draft item win.
pub async fn carry_pr_votes(conn: &mut Conn) -> Result<usize> {
    Ok(diesel::sql_query(format!(
        // Once per link: a vote an editor clears on the draft item must stay cleared.
        "WITH due AS (
            SELECT p.id, p.url_key FROM pr_links p
            WHERE p.pr_state = 'MERGED' AND NOT p.votes_carried
              AND EXISTS (SELECT 1 FROM items it JOIN issues i ON i.id = it.issue_id
                          WHERE (it.url_key = p.url_key OR it.source_key = p.url_key)
                            AND NOT i.published)
         ), done AS (
            UPDATE pr_links SET votes_carried = true WHERE id IN (SELECT id FROM due)
         ), collapsed AS (
            INSERT INTO item_skips (item_id, editor_id)
            SELECT it.id, s.editor_id FROM pr_link_skips s
            JOIN due p ON p.id = s.pr_link_id
            JOIN items it ON it.url_key = p.url_key OR it.source_key = p.url_key
            JOIN issues i ON i.id = it.issue_id AND NOT i.published
            ON CONFLICT DO NOTHING
         )
         INSERT INTO ratings (item_id, editor_id, verdict, created_at)
         SELECT DISTINCT ON (it.id, r.editor_id) it.id, r.editor_id, r.verdict, r.created_at
         FROM pr_link_ratings r
         JOIN users voter ON voter.id = r.editor_id AND {VOTER_COUNTS}
         JOIN due p ON p.id = r.pr_link_id
         JOIN items it ON it.url_key = p.url_key OR it.source_key = p.url_key
         JOIN issues i ON i.id = it.issue_id AND NOT i.published
         ORDER BY it.id, r.editor_id, r.created_at DESC
         ON CONFLICT DO NOTHING",
    ))
    .execute(conn)
    .await?)
}

#[derive(Debug, QueryableByName)]
pub struct OpenPrLink {
    #[diesel(sql_type = Int4)]
    pub id: i32,
    #[diesel(sql_type = Int4)]
    pub pr_number: i32,
    #[diesel(sql_type = Text)]
    pub pr_title: String,
    #[diesel(sql_type = Text)]
    pub pr_author: String,
    #[diesel(sql_type = Timestamptz)]
    pub pr_created_at: chrono::DateTime<chrono::Utc>,
    #[diesel(sql_type = Text)]
    pub url: String,
    #[diesel(sql_type = Text)]
    pub url_key: String,
    #[diesel(sql_type = Text)]
    pub domain: String,
    #[diesel(sql_type = Text)]
    pub title: String,
    #[diesel(sql_type = Text)]
    pub category: String,
    #[diesel(sql_type = Text)]
    pub tags: String,
    #[diesel(sql_type = Nullable<Text>)]
    pub author_github: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    pub accepted_by: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    pub denied_by: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    pub mine: Option<Verdict>,
    /// The viewing editor collapsed it.
    #[diesel(sql_type = Bool)]
    pub collapsed: bool,
    /// "#682" when the PR adds to an issue that's already published.
    #[diesel(sql_type = Nullable<Text>)]
    pub stale_for: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    pub edited_by: Option<String>,
}

pub async fn open_pr_links(conn: &mut Conn, editor_id: i32) -> Result<Vec<OpenPrLink>> {
    Ok(diesel::sql_query(format!(
        "SELECT p.id, p.pr_number, p.pr_title, p.pr_author, p.pr_created_at, p.url, p.url_key,
                p.domain, p.title, p.category, p.tags, p.author_github,
                {},
                EXISTS (SELECT 1 FROM pr_link_skips s
                        WHERE s.pr_link_id = p.id AND s.editor_id = $1) AS collapsed,
                (SELECT coalesce('#' || i.number, i.source_file) FROM issues i
                 WHERE i.source_file = p.draft_file AND i.published) AS stale_for,
                (SELECT e.github_login FROM users e WHERE e.id = p.edited_by) AS edited_by
         FROM pr_links p
         {}
         WHERE p.pr_state = 'OPEN' AND p.pr_number NOT IN (SELECT pr_number FROM section_prs)
         GROUP BY p.id
         ORDER BY p.pr_number, p.id",
        vote_columns("$1"),
        voter_join("pr_link_ratings", "pr_link_id", "p"),
    ))
    .bind::<Int4, _>(editor_id)
    .load(conn)
    .await?)
}

/// Collapses or expands every open link of the PR for this editor only.
pub async fn set_pr_collapsed(
    conn: &mut Conn,
    pr_number: i32,
    editor_id: i32,
    on: bool,
) -> Result<()> {
    let sql = if on {
        "INSERT INTO pr_link_skips (pr_link_id, editor_id)
         SELECT id, $2 FROM pr_links WHERE pr_number = $1 AND pr_state = 'OPEN'
         ON CONFLICT DO NOTHING"
    } else {
        "DELETE FROM pr_link_skips WHERE editor_id = $2
           AND pr_link_id IN (SELECT id FROM pr_links WHERE pr_number = $1)"
    };
    diesel::sql_query(sql)
        .bind::<Int4, _>(pr_number)
        .bind::<Int4, _>(editor_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// What an editor can change on a contributor's link. The URL stays: PRs are matched by it.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = pr_links)]
pub struct PrLinkEdit {
    pub url: String,
    pub title: String,
    pub category: String,
    pub tags: String,
    pub author_github: Option<String>,
}

/// An open PR's link, for editing.
pub async fn open_pr_link(conn: &mut Conn, id: i32) -> Result<Option<PrLinkEdit>> {
    Ok(pr_links::table
        .find(id)
        .filter(pr_links::pr_state.eq(PrState::Open))
        .select(PrLinkEdit::as_select())
        .first(conn)
        .await
        .optional()?)
}

pub async fn update_pr_link(
    conn: &mut Conn,
    id: i32,
    edit: &PrLinkEdit,
    editor_id: i32,
) -> Result<()> {
    diesel::update(
        pr_links::table
            .find(id)
            .filter(pr_links::pr_state.eq(PrState::Open)),
    )
    .set((
        pr_links::title.eq(&edit.title),
        pr_links::category.eq(&edit.category),
        pr_links::tags.eq(&edit.tags),
        pr_links::author_github.eq(&edit.author_github),
        pr_links::edited_by.eq(editor_id),
        pr_links::edited_at.eq(now),
    ))
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn pr_link_is_open(conn: &mut Conn, id: i32) -> Result<bool> {
    Ok(diesel::select(exists(
        pr_links::table
            .find(id)
            .filter(pr_links::pr_state.eq(PrState::Open)),
    ))
    .get_result(conn)
    .await?)
}

#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = pr_links)]
pub struct OpenPrRef {
    pub pr_number: i32,
    pub pr_author: String,
}

/// Open PRs that already propose this link.
pub async fn open_prs_for_key(conn: &mut Conn, key: &str) -> Result<Vec<OpenPrRef>> {
    Ok(pr_links::table
        .filter(pr_links::url_key.eq(key))
        .filter(pr_links::pr_state.eq(PrState::Open))
        .filter(not(pr_links::pr_number.eq_any(section_numbers())))
        .order(pr_links::pr_number)
        .select(OpenPrRef::as_select())
        .load(conn)
        .await?)
}

// ---------- PRs closed from twix ----------

/// Whether twix ever listed this PR as proposing community links.
pub async fn pr_is_known(conn: &mut Conn, pr_number: i32) -> Result<bool> {
    Ok(diesel::select(exists(
        pr_links::table.filter(pr_links::pr_number.eq(pr_number)),
    ))
    .get_result(conn)
    .await?)
}

#[derive(Debug, Queryable)]
pub struct PrClosure {
    pub pr_number: i32,
    pub closed_by: String,
    pub response: close_pr::Kind,
    pub comment_url: String,
    pub closed_at: chrono::DateTime<chrono::Utc>,
}

/// The paper trail of a close; also takes the PR off the open list before the next sync does.
pub async fn record_pr_closure(
    conn: &mut Conn,
    pr_number: i32,
    editor_id: i32,
    response: close_pr::Kind,
    comment_url: &str,
) -> Result<()> {
    use crate::schema::pr_closures::dsl as c;
    conn.transaction::<_, anyhow::Error, _>(async |conn| {
        diesel::insert_into(c::pr_closures)
            .values((
                c::pr_number.eq(pr_number),
                c::closed_by.eq(editor_id),
                c::response.eq(response),
                c::comment_url.eq(comment_url),
            ))
            .execute(conn)
            .await?;
        set_pr_state(conn, pr_number, PrState::Closed).await
    })
    .await
}

/// Links of a PR closed as accepted: added to the draft, or already in another issue.
#[derive(Debug, PartialEq)]
pub struct ClosedLinks {
    pub added: usize,
    pub elsewhere: usize,
}

/// A PR closed as accepted: its links not yet in any issue go into the draft as items submitted
/// by the closing editor, with the PR's counting votes, as a merge would. Links already in
/// another issue stay there, and their PR-link votes keep counting for it. None without a draft.
pub async fn add_closed_pr_links(
    conn: &mut Conn,
    pr_number: i32,
    editor_id: i32,
) -> Result<Option<ClosedLinks>> {
    conn.transaction::<_, anyhow::Error, _>(async |conn| {
        let Some(draft) = current_draft(conn).await? else {
            return Ok(None);
        };
        // An item for the link, also an edited one (source_key), in `issue_id` or not in it.
        const ITEM_FOR: &str =
            "items it WHERE (it.url_key = p.url_key OR it.source_key = p.url_key)";
        #[derive(QueryableByName)]
        struct Count {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            n: i64,
        }
        let elsewhere = diesel::sql_query(format!(
            "SELECT count(*) AS n FROM pr_links p WHERE p.pr_number = $2
               AND EXISTS (SELECT 1 FROM {ITEM_FOR} AND it.issue_id <> $1 AND NOT it.dropped)
               AND NOT EXISTS (SELECT 1 FROM {ITEM_FOR} AND it.issue_id = $1)"
        ))
        .bind::<Int4, _>(draft.id)
        .bind::<Int4, _>(pr_number)
        .get_result::<Count>(conn)
        .await?
        .n;
        // Links already in the draft keep their item; they still get the votes below.
        let added = diesel::sql_query(format!(
            "INSERT INTO items (issue_id, url, url_key, domain, title, category, tags,
                                author_github, submitted_by, source_key)
             SELECT $1, p.url, p.url_key, p.domain, p.title, p.category, p.tags,
                    p.author_github, $3, p.url_key
             FROM pr_links p WHERE p.pr_number = $2
               AND NOT EXISTS (SELECT 1 FROM {ITEM_FOR}
                               AND (it.issue_id = $1 OR NOT it.dropped))
             ON CONFLICT (issue_id, url_key) DO NOTHING"
        ))
        .bind::<Int4, _>(draft.id)
        .bind::<Int4, _>(pr_number)
        .bind::<Int4, _>(editor_id)
        .execute(conn)
        .await?;
        // As carry_pr_votes: once per link, and votes already on the draft item win.
        diesel::sql_query(format!(
            "INSERT INTO ratings (item_id, editor_id, verdict, created_at)
             SELECT it.id, r.editor_id, r.verdict, r.created_at
             FROM pr_links p
             JOIN pr_link_ratings r ON r.pr_link_id = p.id
             JOIN users voter ON voter.id = r.editor_id AND {VOTER_COUNTS}
             JOIN items it ON it.issue_id = $1
                          AND (it.url_key = p.url_key OR it.source_key = p.url_key)
             WHERE p.pr_number = $2 AND NOT p.votes_carried
             ON CONFLICT DO NOTHING"
        ))
        .bind::<Int4, _>(draft.id)
        .bind::<Int4, _>(pr_number)
        .execute(conn)
        .await?;
        // Whoever had collapsed the link keeps it collapsed.
        diesel::sql_query(
            "INSERT INTO item_skips (item_id, editor_id)
             SELECT it.id, s.editor_id
             FROM pr_links p
             JOIN pr_link_skips s ON s.pr_link_id = p.id
             JOIN items it ON it.issue_id = $1
                          AND (it.url_key = p.url_key OR it.source_key = p.url_key)
             WHERE p.pr_number = $2 AND NOT p.votes_carried
             ON CONFLICT DO NOTHING",
        )
        .bind::<Int4, _>(draft.id)
        .bind::<Int4, _>(pr_number)
        .execute(conn)
        .await?;
        // Only links whose votes landed on a draft item: the others keep counting on the PR.
        diesel::sql_query(format!(
            "UPDATE pr_links p SET votes_carried = true
             WHERE p.pr_number = $2 AND EXISTS (SELECT 1 FROM {ITEM_FOR} AND it.issue_id = $1)"
        ))
        .bind::<Int4, _>(draft.id)
        .bind::<Int4, _>(pr_number)
        .execute(conn)
        .await?;
        Ok(Some(ClosedLinks {
            added,
            elsewhere: usize::try_from(elsewhere)?,
        }))
    })
    .await
}

/// Closes since `since`, newest first; `pr_number` narrows it to one PR.
pub async fn pr_closures(
    conn: &mut Conn,
    since: chrono::DateTime<chrono::Utc>,
    pr_number: Option<i32>,
) -> Result<Vec<PrClosure>> {
    use crate::schema::{pr_closures as c, users};
    let mut query = c::table
        .inner_join(users::table)
        .filter(c::closed_at.ge(since))
        .order(c::closed_at.desc())
        .select((
            c::pr_number,
            users::github_login,
            c::response,
            c::comment_url,
            c::closed_at,
        ))
        .into_boxed();
    if let Some(n) = pr_number {
        query = query.filter(c::pr_number.eq(n));
    }
    Ok(query.load(conn).await?)
}
