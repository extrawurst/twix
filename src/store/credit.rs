//! The credit rules: suggestions, rejections, origins (who suggested and who approved a link),
//! and the counts and histories built on them. templates/guide.html ("Credit and history")
//! describes the same rules; change both together.
//!
//! SQL built with `format!` anywhere in store/ only interpolates `&'static str` constants
//! (`SUGGESTIONS`, fixed column names, `ORDER BY` clauses) and fragments built solely from
//! them; every value, user input included, is bound as `$n`.

use std::collections::HashMap;

use anyhow::Result;
use chrono::NaiveDate;
use diesel::{
    prelude::*,
    sql_types::{Array, BigInt, Bool, Date, Int4, Nullable, Text, Timestamptz},
};
use diesel_async::RunQueryDsl;

use super::{Conn, PrState};
use crate::db::text_enum;

/// Votes of users who may vote now count; deactivated users' and readers' votes stay stored
/// but don't count. A SQL condition on the voter, aliased `voter`.
pub(super) const VOTER_COUNTS: &str =
    "voter.deactivated_at IS NULL AND voter.role IN ('editor', 'admin')";

/// accepted_by, denied_by (counting voters) and mine (`editor`'s verdict) over `voter_join`.
pub(super) fn vote_columns(editor: &'static str) -> String {
    format!(
        "string_agg(voter.github_login, ', ' ORDER BY voter.github_login)
             FILTER (WHERE r.verdict = 'accepted') AS accepted_by,
         string_agg(voter.github_login, ', ' ORDER BY voter.github_login)
             FILTER (WHERE r.verdict = 'denied') AS denied_by,
         max(r.verdict) FILTER (WHERE r.editor_id = {editor}) AS mine"
    )
}

/// Ratings `r` from `ratings` on `{target}.id` via `col`, with their counting voter `voter`.
pub(super) fn voter_join(ratings: &'static str, col: &'static str, target: &'static str) -> String {
    format!(
        "LEFT JOIN ({ratings} r JOIN users voter ON voter.id = r.editor_id AND {VOTER_COUNTS})
             ON r.{col} = {target}.id"
    )
}

/// Editors, past ones included: whoever merged a PR, plus editors and admins here. A bulk commit
/// alone doesn't make one: contributors send those too. Lowercase logins.
macro_rules! editors {
    () => {
        "SELECT merged_by FROM pr_submissions WHERE merged_by IS NOT NULL
        UNION SELECT lower(github_login) FROM users WHERE role IN ('editor', 'admin')"
    };
}

/// Contributor proposals that count as suggestions: everyone who proposed a link, whatever
/// happened to their PR. An editor's merged re-add after someone else's merged PR is fixing the
/// draft, not a suggestion. A macro so `concat!` can build on it.
macro_rules! suggestions {
    () => {
        concat!(
            "SELECT s.* FROM pr_submissions s
    WHERE NOT s.bulk AND NOT (s.pr_state = 'MERGED' AND EXISTS (
        SELECT 1 FROM pr_submissions e
        WHERE e.url_key = s.url_key AND NOT e.bulk AND e.pr_state = 'MERGED'
          AND e.github_login <> s.github_login
          AND (e.pr_created_at, e.pr_number) < (s.pr_created_at, s.pr_number))
      AND s.github_login IN (",
            editors!(),
            "))"
        )
    };
}
const SUGGESTIONS: &str = suggestions!();

/// The link decides, not the PR: a suggestion is accepted once its link is in a kept item
/// (published or draft), and rejected once its PR is done and the link is in none.
const REJECTED_PRS: &str = concat!(
    "SELECT sg.* FROM (",
    suggestions!(),
    ") sg WHERE sg.pr_state <> 'OPEN'
      AND NOT EXISTS (SELECT 1 FROM items it WHERE it.url_key = sg.url_key AND NOT it.dropped)"
);

#[derive(Clone, Copy)]
pub enum StatsBy {
    Domain,
    Author,
}

impl StatsBy {
    /// The items column; fixed per variant, so safe to put into SQL.
    fn column(self) -> &'static str {
        match self {
            StatsBy::Domain => "domain",
            StatsBy::Author => "author_github",
        }
    }
}

/// Track record of a domain or author across all issues.
#[derive(Debug, Default, Clone, QueryableByName)]
pub struct Stats {
    #[diesel(sql_type = Text)]
    pub key: String,
    #[diesel(sql_type = BigInt)]
    pub published: i64,
    #[diesel(sql_type = BigInt)]
    pub denied: i64,
    #[diesel(sql_type = BigInt)]
    pub in_draft: i64,
    /// Number, issue and item of the most recent published occurrence, for linking to it.
    #[diesel(sql_type = Nullable<Int4>)]
    pub last_number: Option<i32>,
    #[diesel(sql_type = Nullable<Int4>)]
    pub last_issue_id: Option<i32>,
    #[diesel(sql_type = Nullable<Int4>)]
    pub last_item_id: Option<i32>,
    #[diesel(sql_type = BigInt)]
    pub rejected: i64,
}

pub async fn stats(
    conn: &mut Conn,
    by: StatsBy,
    keys: &[String],
) -> Result<HashMap<String, Stats>> {
    let col = by.column();
    // Only domains have rejected links: pr_submissions knows submitters, not content authors.
    let rejected = match by {
        StatsBy::Domain => format!(
            "SELECT ps.domain AS key, count(DISTINCT ps.url_key) AS rejected FROM ({REJECTED_PRS}) ps
             WHERE ps.domain = ANY($1) GROUP BY ps.domain"
        ),
        StatsBy::Author => "SELECT NULL::text AS key, 0::bigint AS rejected WHERE false".into(),
    };
    // The last_* columns share one total order, so they describe the same item.
    let rows: Vec<Stats> = diesel::sql_query(format!(
        "WITH it AS (
            SELECT it.{col} AS key,
                count(*) FILTER (WHERE i.published AND NOT it.dropped) AS published,
                count(*) FILTER (WHERE EXISTS (
                    SELECT 1 FROM ratings r WHERE r.item_id = it.id AND r.verdict = 'denied')) AS denied,
                count(*) FILTER (WHERE NOT i.published) AS in_draft,
                (array_agg(i.number ORDER BY i.date DESC, it.id DESC) FILTER (WHERE i.published AND NOT it.dropped))[1] AS last_number,
                (array_agg(i.id ORDER BY i.date DESC, it.id DESC) FILTER (WHERE i.published AND NOT it.dropped))[1] AS last_issue_id,
                (array_agg(it.id ORDER BY i.date DESC, it.id DESC) FILTER (WHERE i.published AND NOT it.dropped))[1] AS last_item_id
            FROM items it JOIN issues i ON i.id = it.issue_id
            WHERE it.{col} = ANY($1)
            GROUP BY it.{col}
         ), rj AS ({rejected})
         SELECT coalesce(it.key, rj.key) AS key,
                coalesce(it.published, 0) AS published,
                coalesce(it.denied, 0) AS denied,
                coalesce(it.in_draft, 0) AS in_draft,
                it.last_number, it.last_issue_id, it.last_item_id,
                coalesce(rj.rejected, 0) AS rejected
         FROM it FULL JOIN rj ON rj.key = it.key"
    ))
    .bind::<Array<Text>, _>(keys)
    .load(conn)
    .await?;
    Ok(rows.into_iter().map(|s| (s.key.clone(), s)).collect())
}

#[derive(QueryableByName)]
struct CategoryCount {
    #[diesel(sql_type = Text)]
    category: String,
    #[diesel(sql_type = BigInt)]
    n: i64,
}

/// Published links per current category for a domain or author, most frequent first.
pub async fn category_counts(
    conn: &mut Conn,
    by: StatsBy,
    key: &str,
) -> Result<Vec<(String, i64)>> {
    let col = by.column();
    let rows: Vec<CategoryCount> = diesel::sql_query(format!(
        "SELECT it.category, count(*) AS n
         FROM items it JOIN issues i ON i.id = it.issue_id
         WHERE it.{col} = $1 AND i.published AND NOT it.dropped AND it.category = ANY($2)
         GROUP BY it.category
         ORDER BY n DESC"
    ))
    .bind::<Text, _>(key)
    .bind::<Array<Text>, _>(crate::twir::CATEGORIES)
    .load(conn)
    .await?;
    Ok(rows.into_iter().map(|r| (r.category, r.n)).collect())
}

/// How a link reached an issue through PRs: everyone who suggested it (first proposer first), and
/// the editor who approved it (merged an outside PR, or opened the community PR carrying it).
#[derive(Debug, Clone, QueryableByName)]
pub struct PrOrigin {
    #[diesel(sql_type = Text)]
    pub url_key: String,
    #[diesel(sql_type = Array<Text>)]
    pub submitters: Vec<String>,
    /// The first suggestion's PR.
    #[diesel(sql_type = Nullable<Int4>)]
    pub pr_number: Option<i32>,
    /// When the first suggestion's PR was opened.
    #[diesel(sql_type = Nullable<Timestamptz>)]
    pub proposed_at: Option<chrono::DateTime<chrono::Utc>>,
    #[diesel(sql_type = Nullable<Text>)]
    pub approver: Option<String>,
    #[diesel(sql_type = Nullable<Int4>)]
    pub merged_pr: Option<i32>,
}

impl PrOrigin {
    /// The merged PR, when it isn't the one the submitter opened (e.g. an editor's batch PR).
    pub fn merged_elsewhere(&self) -> Option<i32> {
        self.merged_pr.filter(|m| Some(*m) != self.pr_number)
    }
}

/// Joins adding the origin of the link whose `url_key` is the SQL expression `key`: `os` (its
/// submitters and first PR) and `om` (approver and merged PR), as in [`PrOrigin`].
fn origin_laterals(key: &'static str) -> String {
    // An editor's batch PR names its author; anyone else's PR, even one an editor pushed to, its
    // merger.
    let by_author = concat!(
        "((s.bulk OR s.github_login <> s.pr_author) AND s.pr_author IN (",
        editors!(),
        "))"
    );
    format!(
        "
    LEFT JOIN LATERAL (SELECT coalesce(array_agg(g.login ORDER BY g.at, g.pr), '{{}}') AS submitters,
                              (array_agg(g.pr ORDER BY g.at, g.pr))[1] AS pr_number,
                              min(g.at) AS proposed_at
                       FROM (SELECT github_login AS login, min(pr_created_at) AS at,
                                    min(pr_number) AS pr
                             FROM ({SUGGESTIONS}) sg WHERE sg.url_key = {key}
                             GROUP BY github_login) g) os ON true
    LEFT JOIN LATERAL (SELECT m.approver, m.merged_pr
                       FROM (SELECT CASE WHEN {by_author} THEN s.pr_author ELSE s.merged_by END
                                      AS approver,
                                    s.pr_number AS merged_pr, s.merged_by,
                                    coalesce(s.pr_merged_at, s.pr_created_at) AS at
                             FROM pr_submissions s
                             WHERE s.url_key = {key} AND s.pr_state = 'MERGED') m
                       -- A PR whose commits landed via another PR counts as merged, with no
                       -- merger: it names nobody unless an editor opened it.
                       WHERE m.approver IS NOT NULL
                       -- The first merge names the approver; rows from before mergedAt was
                       -- stored fall back to when their PR was opened. A PR carried by another
                       -- one merges seconds after it, or in the same second.
                       ORDER BY m.at, m.merged_by IS NULL, m.merged_pr
                       LIMIT 1) om ON true"
    )
}

/// The first editor who voted ✓ on the item whose id is the SQL expression `item`, or on its link
/// in a contributor PR: such votes only move to the item once that PR is merged or closed as
/// accepted. A PR-link ✓ counts only if it hasn't moved yet, its voter has no vote on the item
/// (that one is their last word), and it was cast in this issue's cycle: after the issue before
/// it came out, and at most a day after its date (a late release, a US evening), so a later
/// tidy-up doesn't count. A vote in twix wins over the PR history, which names the batch PR's
/// author.
fn vote_approver(item: &'static str) -> String {
    format!(
        "(SELECT v.login FROM (
            SELECT e.github_login AS login, r.created_at, e.id FROM ratings r
            JOIN users e ON e.id = r.editor_id
            WHERE r.item_id = {item} AND r.verdict = 'accepted'
            UNION ALL
            SELECT e.github_login, r.created_at, e.id FROM pr_link_ratings r
            JOIN users e ON e.id = r.editor_id
            JOIN pr_links pl ON pl.id = r.pr_link_id AND NOT pl.votes_carried
            JOIN items vi ON vi.id = {item}
                         AND (vi.url_key = pl.url_key OR vi.source_key = pl.url_key)
            JOIN issues vis ON vis.id = vi.issue_id
            WHERE r.verdict = 'accepted'
              AND (r.created_at AT TIME ZONE 'UTC')::date <= vis.date + 1
              AND NOT EXISTS (SELECT 1 FROM issues other WHERE other.published
                              AND other.date < vis.date
                              AND other.date > (r.created_at AT TIME ZONE 'UTC')::date)
              AND NOT EXISTS (SELECT 1 FROM ratings own
                              WHERE own.item_id = vi.id AND own.editor_id = r.editor_id)
          ) v ORDER BY v.created_at, v.id LIMIT 1)"
    )
}

/// Per item, its approver by vote (see `vote_approver`).
pub async fn vote_approvers(conn: &mut Conn, items: &[i32]) -> Result<HashMap<i32, String>> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Int4)]
        id: i32,
        #[diesel(sql_type = Text)]
        approver: String,
    }
    let rows: Vec<Row> = diesel::sql_query(format!(
        "SELECT k.id, a.approver FROM unnest($1::int4[]) AS k(id)
         CROSS JOIN LATERAL (SELECT {} AS approver) a WHERE a.approver IS NOT NULL",
        vote_approver("k.id")
    ))
    .bind::<Array<Int4>, _>(items)
    .load(conn)
    .await?;
    Ok(rows.into_iter().map(|r| (r.id, r.approver)).collect())
}

pub async fn pr_origins(conn: &mut Conn, keys: &[String]) -> Result<HashMap<String, PrOrigin>> {
    let rows: Vec<PrOrigin> = diesel::sql_query(format!(
        "SELECT k.url_key, os.submitters, os.pr_number, os.proposed_at,
                nullif(om.approver, '') AS approver, om.merged_pr
         FROM unnest($1::text[]) AS k(url_key)
         {}
         WHERE cardinality(os.submitters) > 0 OR om.approver IS NOT NULL",
        origin_laterals("k.url_key")
    ))
    .bind::<Array<Text>, _>(keys)
    .load(conn)
    .await?;
    Ok(rows.into_iter().map(|r| (r.url_key.clone(), r)).collect())
}

/// Earlier proposals of a link that ended not accepted, newest first.
#[derive(Debug, Clone, QueryableByName)]
pub struct Rejection {
    #[diesel(sql_type = Text)]
    pub url_key: String,
    #[diesel(sql_type = Text)]
    pub github_login: String,
    #[diesel(sql_type = Int4)]
    pub pr_number: i32,
    #[diesel(sql_type = Nullable<Text>)]
    pub reason: Option<String>,
}

pub async fn rejections(conn: &mut Conn, keys: &[String]) -> Result<Vec<Rejection>> {
    Ok(diesel::sql_query(format!(
        "SELECT url_key, github_login, pr_number, reason FROM ({REJECTED_PRS}) r
         WHERE url_key = ANY($1) ORDER BY pr_created_at DESC"
    ))
    .bind::<Array<Text>, _>(keys)
    .load(conn)
    .await?)
}

// ---------- history per domain / GitHub user ----------

#[derive(Clone, Copy)]
pub enum HistoryBy<'a> {
    Domain(&'a str),
    /// Content author or PR submitter.
    Login(&'a str),
}

text_enum! {
    /// Where a link in a domain's or person's history ended up.
    #[derive(Hash)]
    pub enum HistoryKind {
        Published => "published",
        Draft => "draft",
        Rejected => "rejected",
    }
}

#[derive(Debug, QueryableByName)]
pub struct HistoryRow {
    #[diesel(sql_type = Text)]
    pub kind: HistoryKind,
    #[diesel(sql_type = Text)]
    pub title: String,
    #[diesel(sql_type = Text)]
    pub url: String,
    #[diesel(sql_type = Date)]
    pub date: NaiveDate,
    #[diesel(sql_type = Nullable<Int4>)]
    pub issue_id: Option<i32>,
    #[diesel(sql_type = Nullable<Int4>)]
    pub issue_number: Option<i32>,
    #[diesel(sql_type = Nullable<Int4>)]
    pub item_id: Option<i32>,
    #[diesel(sql_type = Nullable<Text>)]
    pub category: Option<String>,
    #[diesel(sql_type = Text)]
    pub domain: String,
    #[diesel(sql_type = Nullable<Text>)]
    pub author: Option<String>,
    #[diesel(sql_type = Nullable<Int4>)]
    pub pr_number: Option<i32>,
    #[diesel(sql_type = Array<Text>)]
    pub submitters: Vec<String>,
    #[diesel(sql_type = Nullable<Text>)]
    pub approver: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    pub reason: Option<String>,
    /// An editor voted to deny the item.
    #[diesel(sql_type = Bool)]
    pub denied: bool,
}

/// Published and draft links plus rejected ones, as one list.
fn history_sql(by: HistoryBy<'_>) -> String {
    // Fragments are fixed per variant; the value is always bound as $1.
    let (items_where, rejected_where) = match by {
        HistoryBy::Domain(_) => ("it.domain = $1", "domain = $1"),
        HistoryBy::Login(_) => (
            "(it.author_github = $1 OR $1 = ANY(os.submitters))",
            "github_login = $1",
        ),
    };
    let origin = origin_laterals("it.url_key");
    let vote = vote_approver("it.id");
    // NOT MATERIALIZED keeps today's plan: both uses get the outer filters pushed into them.
    format!(
        "WITH rj AS NOT MATERIALIZED ({REJECTED_PRS})
         SELECT CASE WHEN i.published THEN 'published' ELSE 'draft' END AS kind,
                it.title, it.url, i.date, i.id AS issue_id, i.number AS issue_number,
                it.id AS item_id, it.category, it.domain, it.author_github AS author,
                os.pr_number,
                CASE WHEN se.github_login IS NOT NULL THEN ARRAY[se.github_login]
                     ELSE os.submitters END AS submitters,
                coalesce({vote}, nullif(om.approver, '')) AS approver,
                NULL::text AS reason,
                EXISTS (SELECT 1 FROM ratings r WHERE r.item_id = it.id AND r.verdict = 'denied') AS denied
         FROM items it
         JOIN issues i ON i.id = it.issue_id
         LEFT JOIN users se ON se.id = it.submitted_by
         {origin}
         WHERE {items_where} AND NOT it.dropped
         UNION ALL
         SELECT 'rejected', ps.title, ps.url, ps.pr_created_at::date, NULL, NULL, NULL, NULL,
                ps.domain, NULL, ps.pr_number, rs.submitters, NULL, ps.reason, false
         FROM (SELECT DISTINCT ON (url_key) * FROM rj
               WHERE {rejected_where}
               ORDER BY url_key, pr_created_at DESC) ps
         -- Every proposer of the link, not just the one the filter matched.
         CROSS JOIN LATERAL (SELECT array_agg(DISTINCT a.github_login) AS submitters
                             FROM rj a WHERE a.url_key = ps.url_key) rs"
    )
}

fn history_value(by: HistoryBy<'_>) -> &str {
    match by {
        HistoryBy::Domain(v) | HistoryBy::Login(v) => v,
    }
}

/// Newest first, at most `limit`; `kind` narrows to one kind.
pub async fn history(
    conn: &mut Conn,
    by: HistoryBy<'_>,
    kind: Option<HistoryKind>,
    limit: i64,
) -> Result<Vec<HistoryRow>> {
    Ok(diesel::sql_query(format!(
        "SELECT * FROM ({}) h WHERE ($2::text IS NULL OR h.kind = $2)
         ORDER BY h.date DESC, h.item_id DESC NULLS LAST LIMIT $3",
        history_sql(by)
    ))
    .bind::<Text, _>(history_value(by))
    .bind::<Nullable<Text>, _>(kind)
    .bind::<BigInt, _>(limit)
    .load(conn)
    .await?)
}

#[derive(QueryableByName)]
struct KindCount {
    #[diesel(sql_type = Text)]
    kind: HistoryKind,
    #[diesel(sql_type = BigInt)]
    n: i64,
}

pub async fn history_counts(
    conn: &mut Conn,
    by: HistoryBy<'_>,
) -> Result<HashMap<HistoryKind, i64>> {
    let rows: Vec<KindCount> = diesel::sql_query(format!(
        "SELECT kind, count(*) AS n FROM ({}) h GROUP BY kind",
        history_sql(by)
    ))
    .bind::<Text, _>(history_value(by))
    .load(conn)
    .await?;
    Ok(rows.into_iter().map(|r| (r.kind, r.n)).collect())
}

// ---------- archive overviews ----------

#[derive(Debug, QueryableByName)]
pub struct DomainSummary {
    #[diesel(sql_type = Text)]
    pub domain: String,
    #[diesel(sql_type = BigInt)]
    pub published: i64,
    #[diesel(sql_type = BigInt)]
    pub rejected: i64,
    #[diesel(sql_type = BigInt)]
    pub in_draft: i64,
    #[diesel(sql_type = BigInt)]
    pub authors: i64,
    #[diesel(sql_type = Nullable<Date>)]
    pub last_date: Option<NaiveDate>,
    #[diesel(sql_type = BigInt)]
    pub total: i64,
}

#[derive(Clone, Copy, PartialEq)]
pub enum DomainSort {
    Published,
    Rejected,
    Recent,
}

/// One page of domains; `total` repeats the number of matching domains on every row.
pub async fn domain_summaries(
    conn: &mut Conn,
    search: Option<&str>,
    sort: DomainSort,
    limit: i64,
    offset: i64,
) -> Result<Vec<DomainSummary>> {
    let order = match sort {
        DomainSort::Published => "published DESC, rejected DESC, domain",
        DomainSort::Rejected => "rejected DESC, published DESC, domain",
        DomainSort::Recent => "last_date DESC NULLS LAST, published DESC, domain",
    };
    Ok(diesel::sql_query(format!(
        "WITH pub AS (
            SELECT it.domain, count(*) AS published, count(DISTINCT it.author_github) AS authors,
                   max(i.date) AS last_date
            FROM items it JOIN issues i ON i.id = it.issue_id
            WHERE i.published AND NOT it.dropped GROUP BY it.domain
         ), dr AS (
            SELECT it.domain, count(*) AS in_draft
            FROM items it JOIN issues i ON i.id = it.issue_id
            WHERE NOT i.published GROUP BY it.domain
         ), rj AS (
            SELECT domain, count(DISTINCT url_key) AS rejected FROM ({REJECTED_PRS}) r GROUP BY domain
         ), d AS (
            SELECT coalesce(pub.domain, rj.domain, dr.domain) AS domain,
                   coalesce(pub.published, 0) AS published, coalesce(rj.rejected, 0) AS rejected,
                   coalesce(dr.in_draft, 0) AS in_draft, coalesce(pub.authors, 0) AS authors,
                   pub.last_date
            FROM pub FULL JOIN rj USING (domain) FULL JOIN dr USING (domain)
         )
         SELECT *, count(*) OVER () AS total FROM d
         WHERE $1::text IS NULL OR domain ILIKE '%' || $1 || '%'
         ORDER BY {order} LIMIT $2 OFFSET $3"
    ))
    .bind::<Nullable<Text>, _>(search)
    .bind::<BigInt, _>(limit)
    .bind::<BigInt, _>(offset)
    .load(conn)
    .await?)
}

#[derive(Debug, QueryableByName)]
pub struct ContributorSummary {
    #[diesel(sql_type = Text)]
    pub login: String,
    /// Published links they suggested via PR, whichever suggestion got merged.
    #[diesel(sql_type = BigInt)]
    pub accepted: i64,
    #[diesel(sql_type = BigInt)]
    pub rejected: i64,
    /// Published links they wrote (author handle on the item).
    #[diesel(sql_type = BigInt)]
    pub authored: i64,
    /// Published links they approved as an editor.
    #[diesel(sql_type = BigInt)]
    pub approved: i64,
    #[diesel(sql_type = BigInt)]
    pub total: i64,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ContributorSort {
    Accepted,
    Rejected,
    Authored,
    Approved,
}

/// CTEs ending in `c`, the Contributors table: one row per login. Shared with the header count.
fn contributors_cte() -> String {
    let origin = origin_laterals("p.url_key");
    let vote = vote_approver("p.id");
    format!(
        "p AS (
            -- Every published appearance, like the domain counts and the history pages.
            SELECT it.id, it.url_key, it.author_github FROM items it
            JOIN issues i ON i.id = it.issue_id WHERE i.published AND NOT it.dropped
         ), o AS (
            SELECT p.url_key, p.author_github, os.submitters,
                   coalesce({vote}, nullif(om.approver, '')) AS approver
            FROM p {origin}
         ), acc AS (
            SELECT login, count(*) AS accepted FROM o, unnest(o.submitters) AS login GROUP BY 1
         ), apr AS (
            SELECT approver AS login, count(*) AS approved FROM o
            WHERE approver IS NOT NULL GROUP BY 1
         ), aut AS (
            SELECT author_github AS login, count(*) AS authored FROM o
            WHERE author_github IS NOT NULL GROUP BY 1
         ), rj AS (
            SELECT github_login AS login, count(DISTINCT url_key) AS rejected
            FROM ({REJECTED_PRS}) r GROUP BY 1
         ), c AS (
            SELECT login, coalesce(acc.accepted, 0) AS accepted, coalesce(rj.rejected, 0) AS rejected,
                   coalesce(aut.authored, 0) AS authored, coalesce(apr.approved, 0) AS approved
            FROM acc FULL JOIN rj USING (login) FULL JOIN aut USING (login)
                 FULL JOIN apr USING (login)
            WHERE login <> 'ghost'
         )"
    )
}

pub async fn contributor_summaries(
    conn: &mut Conn,
    search: Option<&str>,
    sort: ContributorSort,
    limit: i64,
    offset: i64,
) -> Result<Vec<ContributorSummary>> {
    let order = match sort {
        ContributorSort::Accepted => "accepted DESC, authored DESC, login",
        ContributorSort::Rejected => "rejected DESC, accepted DESC, login",
        ContributorSort::Authored => "authored DESC, accepted DESC, login",
        ContributorSort::Approved => "approved DESC, accepted DESC, login",
    };
    let cte = contributors_cte();
    Ok(diesel::sql_query(format!(
        "WITH {cte}
         SELECT *, count(*) OVER () AS total FROM c
         WHERE $1::text IS NULL OR login ILIKE '%' || $1 || '%'
         ORDER BY {order} LIMIT $2 OFFSET $3"
    ))
    .bind::<Nullable<Text>, _>(search)
    .bind::<BigInt, _>(limit)
    .bind::<BigInt, _>(offset)
    .load(conn)
    .await?)
}

#[derive(Debug, QueryableByName)]
pub struct ArchiveTotals {
    #[diesel(sql_type = BigInt)]
    pub issues: i64,
    #[diesel(sql_type = BigInt)]
    pub links: i64,
    #[diesel(sql_type = BigInt)]
    pub domains: i64,
    #[diesel(sql_type = BigInt)]
    pub contributors: i64,
    #[diesel(sql_type = BigInt)]
    pub rejected: i64,
}

pub async fn archive_totals(conn: &mut Conn) -> Result<ArchiveTotals> {
    let cte = contributors_cte();
    Ok(diesel::sql_query(format!(
        "WITH {cte}
         SELECT (SELECT count(*) FROM issues WHERE published) AS issues,
                (SELECT count(*) FROM items it JOIN issues i ON i.id = it.issue_id
                 WHERE i.published AND NOT it.dropped) AS links,
                (SELECT count(DISTINCT it.domain) FROM items it JOIN issues i ON i.id = it.issue_id
                 WHERE i.published AND NOT it.dropped) AS domains,
                (SELECT count(*) FROM c) AS contributors,
                (SELECT count(DISTINCT url_key) FROM ({REJECTED_PRS}) r) AS rejected"
    ))
    .get_result(conn)
    .await?)
}

/// Every PR that proposed this link, oldest first; bulk rows are editors compiling links.
#[derive(Debug, QueryableByName)]
pub struct PrEvent {
    #[diesel(sql_type = Int4)]
    pub pr_number: i32,
    #[diesel(sql_type = Text)]
    pub pr_state: PrState,
    #[diesel(sql_type = Text)]
    pub github_login: String,
    #[diesel(sql_type = Text)]
    pub pr_author: String,
    #[diesel(sql_type = Nullable<Text>)]
    pub merged_by: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    pub reason: Option<String>,
    #[diesel(sql_type = Bool)]
    pub bulk: bool,
    #[diesel(sql_type = Date)]
    pub date: NaiveDate,
}

pub async fn pr_events(conn: &mut Conn, key: &str) -> Result<Vec<PrEvent>> {
    Ok(diesel::sql_query(
        "SELECT pr_number, pr_state, github_login, pr_author, merged_by, reason, bulk,
                pr_created_at::date AS date
         FROM pr_submissions s WHERE url_key = $1
           -- A section PR closed unmerged was replaced, not a rejection of the link.
           AND NOT (pr_state = 'CLOSED'
                    AND EXISTS (SELECT 1 FROM section_prs sp WHERE sp.pr_number = s.pr_number))
         ORDER BY pr_created_at, pr_number",
    )
    .bind::<Text, _>(key)
    .load(conn)
    .await?)
}

/// A contributor's PR track record, counted like the Contributors table.
#[derive(Debug, Default, Clone, QueryableByName)]
pub struct SubmitterStats {
    #[diesel(sql_type = Text)]
    pub login: String,
    /// Published appearances of links they suggested.
    #[diesel(sql_type = BigInt)]
    pub accepted: i64,
    #[diesel(sql_type = BigInt)]
    pub rejected: i64,
}

/// Limited to `logins`, so it only scans what they ever proposed.
pub async fn submitter_stats(
    conn: &mut Conn,
    logins: &[String],
) -> Result<HashMap<String, SubmitterStats>> {
    if logins.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<SubmitterStats> = diesel::sql_query(format!(
        "WITH k AS (
            SELECT DISTINCT url_key FROM pr_submissions
            WHERE github_login = ANY($1) AND NOT bulk
         ), p AS (
            SELECT it.url_key FROM items it
            JOIN issues i ON i.id = it.issue_id AND i.published AND NOT it.dropped
            JOIN k USING (url_key)
         ), acc AS (
            SELECT login, count(*) AS accepted FROM p {origin}, unnest(os.submitters) AS login
            WHERE login = ANY($1) GROUP BY 1
         ), rj AS (
            SELECT github_login AS login, count(DISTINCT url_key) AS rejected
            FROM ({REJECTED_PRS}) r WHERE github_login = ANY($1) GROUP BY 1
         )
         SELECT login, coalesce(acc.accepted, 0) AS accepted, coalesce(rj.rejected, 0) AS rejected
         FROM acc FULL JOIN rj USING (login)",
        origin = origin_laterals("p.url_key"),
    ))
    .bind::<Array<Text>, _>(logins)
    .load(conn)
    .await?;
    Ok(rows.into_iter().map(|r| (r.login.clone(), r)).collect())
}

#[derive(Debug, QueryableByName)]
pub struct EditorSummary {
    #[diesel(sql_type = Text)]
    pub login: String,
    /// Published links credited to them as approver, as on the Contributors tab.
    #[diesel(sql_type = BigInt)]
    pub approved: i64,
    /// Merged PRs they opened with a batch commit (more than 5 links), or as a section PR.
    #[diesel(sql_type = BigInt)]
    pub batch_prs: i64,
    #[diesel(sql_type = BigInt)]
    pub merged: i64,
    /// Their role here, if they have access.
    #[diesel(sql_type = Nullable<Text>)]
    pub role: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum EditorSort {
    Approved,
    Batches,
    Merged,
}

/// Everyone counted as an editor ([`editors!`]), with what they're credited for.
pub async fn editor_summaries(conn: &mut Conn, sort: EditorSort) -> Result<Vec<EditorSummary>> {
    let order = match sort {
        EditorSort::Approved => "approved DESC, batch_prs DESC, login",
        EditorSort::Batches => "batch_prs DESC, approved DESC, login",
        EditorSort::Merged => "merged DESC, approved DESC, login",
    };
    let cte = contributors_cte();
    let editors = editors!();
    Ok(diesel::sql_query(format!(
        "WITH {cte}, ed(login) AS ({editors}), bp AS (
            SELECT lower(pr_author) AS login, count(DISTINCT pr_number) AS batch_prs
            FROM pr_submissions WHERE bulk AND pr_state = 'MERGED' GROUP BY 1
         ), mg AS (
            SELECT lower(merged_by) AS login, count(DISTINCT pr_number) AS merged
            FROM pr_submissions WHERE merged_by IS NOT NULL GROUP BY 1
         ), ap AS (
            SELECT lower(login) AS login, sum(approved)::bigint AS approved FROM c GROUP BY 1
         )
         SELECT ed.login, coalesce(ap.approved, 0) AS approved,
                coalesce(bp.batch_prs, 0) AS batch_prs, coalesce(mg.merged, 0) AS merged,
                e.role
         FROM ed LEFT JOIN ap USING (login) LEFT JOIN bp USING (login) LEFT JOIN mg USING (login)
         LEFT JOIN users e ON lower(e.github_login) = ed.login AND e.deactivated_at IS NULL
         WHERE ed.login <> 'ghost'
         ORDER BY {order}"
    ))
    .load(conn)
    .await?)
}

/// A merged PR with a batch commit, or a section PR, as attributed to its author.
#[derive(Debug, QueryableByName)]
pub struct BatchPr {
    #[diesel(sql_type = Int4)]
    pub pr_number: i32,
    #[diesel(sql_type = Timestamptz)]
    pub created_at: chrono::DateTime<chrono::Utc>,
    #[diesel(sql_type = Text)]
    pub pr_state: String,
    #[diesel(sql_type = Nullable<Text>)]
    pub merged_by: Option<String>,
    /// Links in its batch commits.
    #[diesel(sql_type = BigInt)]
    pub links: i64,
    /// Who wrote those commits, if not only the PR author. Section PRs' rows are all the
    /// author's, so only they show.
    #[diesel(sql_type = Array<Text>)]
    pub commit_authors: Vec<String>,
}

pub async fn batch_prs(conn: &mut Conn, login: &str) -> Result<Vec<BatchPr>> {
    Ok(diesel::sql_query(
        "SELECT pr_number, min(pr_created_at) AS created_at, min(pr_state) AS pr_state,
                min(merged_by) AS merged_by, count(*) AS links,
                array_agg(DISTINCT github_login ORDER BY github_login) AS commit_authors
         FROM pr_submissions WHERE bulk AND pr_state = 'MERGED' AND lower(pr_author) = lower($1)
         GROUP BY pr_number ORDER BY created_at DESC, pr_number DESC",
    )
    .bind::<Text, _>(login)
    .load(conn)
    .await?)
}
