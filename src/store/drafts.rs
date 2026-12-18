//! Issues and their items, votes on items, and rekeying.

use std::collections::HashSet;

use anyhow::Result;
use chrono::NaiveDate;
use diesel::{
    prelude::*,
    sql_types::{Array, BigInt, Bool, Date, Int4, Nullable, Text, Timestamptz},
    upsert::excluded,
};
use diesel_async::{AsyncConnection, RunQueryDsl};

use super::{
    Conn, Verdict,
    credit::{VOTER_COUNTS, vote_columns, voter_join},
};
use crate::schema::{issues, items, ratings};

#[derive(Debug, Clone, Queryable, Selectable)]
#[diesel(table_name = issues)]
pub struct Issue {
    pub id: i32,
    /// File name in the repo's `draft/` or `content/`.
    pub source_file: String,
    pub number: Option<i32>,
    pub date: NaiveDate,
    pub published: bool,
}

#[derive(Insertable)]
#[diesel(table_name = items)]
pub struct NewItem {
    pub issue_id: i32,
    pub url: String,
    pub url_key: String,
    pub domain: String,
    pub title: String,
    pub category: String,
    pub tags: String,
    pub author_github: Option<String>,
    pub submitted_by: Option<i32>,
    pub source_key: Option<String>,
}

pub async fn current_draft(conn: &mut Conn) -> Result<Option<Issue>> {
    Ok(issues::table
        .filter(issues::published.eq(false))
        .order(issues::date.desc())
        .select(Issue::as_select())
        .first(conn)
        .await
        .optional()?)
}

/// Which of `keys` are already in a published issue.
pub async fn published_keys(conn: &mut Conn, keys: &[String]) -> Result<HashSet<String>> {
    Ok(items::table
        .inner_join(issues::table)
        .filter(issues::published.eq(true))
        .filter(items::dropped.eq(false))
        .filter(items::url_key.eq_any(keys))
        .select(items::url_key)
        .distinct()
        .load::<String>(conn)
        .await?
        .into_iter()
        .collect())
}

pub async fn published_files(conn: &mut Conn) -> Result<HashSet<String>> {
    Ok(issues::table
        .filter(issues::published.eq(true))
        .select(issues::source_file)
        .load::<String>(conn)
        .await?
        .into_iter()
        .collect())
}

pub async fn upsert_issue(
    conn: &mut Conn,
    source_file: &str,
    number: Option<i32>,
    date: NaiveDate,
    published: bool,
) -> Result<i32> {
    Ok(diesel::insert_into(issues::table)
        .values((
            issues::source_file.eq(source_file),
            issues::number.eq(number),
            issues::date.eq(date),
            issues::published.eq(published),
        ))
        .on_conflict(issues::source_file)
        .do_update()
        .set((
            issues::number.eq(excluded(issues::number)),
            issues::date.eq(excluded(issues::date)),
            // Never back to draft: a slower, older import run mustn't undo a newer publish.
            issues::published.eq(issues::published.or(excluded(issues::published))),
        ))
        .returning(issues::id)
        .get_result(conn)
        .await?)
}

/// Skips items already in that issue, also ones an editor has since changed the URL of.
pub async fn insert_items(conn: &mut Conn, new: &[NewItem]) -> Result<usize> {
    let Some(issue_id) = new.first().map(|n| n.issue_id) else {
        return Ok(0);
    };
    let known: HashSet<String> = items::table
        .filter(items::issue_id.eq(issue_id))
        .select(items::source_key)
        .load::<Option<String>>(conn)
        .await?
        .into_iter()
        .flatten()
        .collect();
    let new: Vec<&NewItem> = new
        .iter()
        .filter(|n| n.source_key.as_ref().is_none_or(|k| !known.contains(k)))
        .collect();
    let mut inserted = 0;
    for chunk in new.chunks(500) {
        inserted += diesel::insert_into(items::table)
            .values(chunk.to_vec())
            .on_conflict_do_nothing()
            .execute(conn)
            .await?;
    }
    Ok(inserted)
}

pub async fn insert_item(conn: &mut Conn, new: &NewItem) -> Result<i32> {
    Ok(diesel::insert_into(items::table)
        .values(new)
        .returning(items::id)
        .get_result(conn)
        .await?)
}

/// Once an issue is published its markdown decides: items missing from it were left out by editors
/// and get marked dropped.
pub async fn mark_dropped(conn: &mut Conn, issue_id: i32, kept: &[String]) -> Result<usize> {
    Ok(diesel::sql_query(
        "UPDATE items SET dropped = NOT (url_key = ANY($2) OR coalesce(source_key = ANY($2), false))
         WHERE issue_id = $1
           AND dropped <> NOT (url_key = ANY($2) OR coalesce(source_key = ANY($2), false))",
    )
    .bind::<Int4, _>(issue_id)
    .bind::<Array<Text>, _>(kept)
    .execute(conn)
    .await?)
}

/// Links submitted here after the links of the latest published issue's merged section PR were
/// read couldn't be in it, so instead of staying dropped they move on to the next draft, votes
/// and all. Imported links (no `submitted_by`) were left out in git on purpose and, like denied
/// ones, stay dropped. Without a merged section PR the issue came out another way: nothing moves.
pub async fn carry_late_links(conn: &mut Conn) -> Result<usize> {
    Ok(diesel::sql_query(format!(
        "WITH src AS (
             SELECT i.id, i.date,
                    (SELECT max(s.updated_at) FROM section_prs s
                     WHERE s.issue_id = i.id AND s.state = 'MERGED') AS pushed
             FROM issues i WHERE i.published ORDER BY i.date DESC LIMIT 1
         ), dst AS (
             SELECT d.id FROM issues d, src
             WHERE NOT d.published AND d.date > src.date ORDER BY d.date DESC LIMIT 1
         )
         UPDATE items it SET issue_id = dst.id, dropped = false
         FROM src, dst
         WHERE it.issue_id = src.id AND it.dropped AND it.submitted_by IS NOT NULL
           AND it.created_at > src.pushed
           AND NOT EXISTS (SELECT 1 FROM items o WHERE o.issue_id = dst.id
                           AND (o.url_key IN (it.url_key, it.source_key)
                                OR o.source_key IN (it.url_key, it.source_key)))
           AND NOT EXISTS (SELECT 1 FROM ratings r JOIN users voter ON voter.id = r.editor_id
                           WHERE r.item_id = it.id AND r.verdict = 'denied' AND {VOTER_COUNTS})"
    ))
    .execute(conn)
    .await?)
}

/// Every earlier occurrence of a link, newest first.
#[derive(Debug, QueryableByName)]
pub struct Seen {
    #[diesel(sql_type = Int4)]
    pub item_id: i32,
    #[diesel(sql_type = Text)]
    pub url_key: String,
    #[diesel(sql_type = Text)]
    pub title: String,
    #[diesel(sql_type = Text)]
    pub category: String,
    #[diesel(sql_type = Int4)]
    pub issue_id: i32,
    #[diesel(sql_type = Nullable<Int4>)]
    pub number: Option<i32>,
    #[diesel(sql_type = Date)]
    pub date: NaiveDate,
    #[diesel(sql_type = Bool)]
    pub published: bool,
    #[diesel(sql_type = Bool)]
    pub denied: bool,
}

pub async fn find_by_keys(conn: &mut Conn, keys: &[String]) -> Result<Vec<Seen>> {
    Ok(diesel::sql_query(
        "SELECT it.id AS item_id, it.url_key, it.title, it.category, i.id AS issue_id,
                i.number, i.date, i.published,
                EXISTS (SELECT 1 FROM ratings r WHERE r.item_id = it.id AND r.verdict = 'denied') AS denied
         FROM items it JOIN issues i ON i.id = it.issue_id
         WHERE it.url_key = ANY($1) AND NOT it.dropped
         ORDER BY i.date DESC",
    )
    .bind::<Array<Text>, _>(keys)
    .load(conn)
    .await?)
}

#[derive(Debug, QueryableByName)]
pub struct DraftItem {
    #[diesel(sql_type = Int4)]
    pub id: i32,
    #[diesel(sql_type = Text)]
    pub url: String,
    #[diesel(sql_type = Text)]
    pub url_key: String,
    /// The key it was imported or submitted with, before any URL edit.
    #[diesel(sql_type = Nullable<Text>)]
    pub source_key: Option<String>,
    #[diesel(sql_type = Text)]
    pub title: String,
    #[diesel(sql_type = Text)]
    pub category: String,
    #[diesel(sql_type = Text)]
    pub tags: String,
    #[diesel(sql_type = Text)]
    pub domain: String,
    #[diesel(sql_type = Nullable<Text>)]
    pub author_github: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    pub submitted_by: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    pub edited_by: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    pub accepted_by: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    pub denied_by: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    pub mine: Option<Verdict>,
    /// The viewing editor collapsed it.
    #[diesel(sql_type = Bool)]
    pub collapsed: bool,
    #[diesel(sql_type = Timestamptz)]
    pub created_at: chrono::DateTime<chrono::Utc>,
}

pub async fn draft_items(conn: &mut Conn, issue_id: i32, editor_id: i32) -> Result<Vec<DraftItem>> {
    Ok(diesel::sql_query(format!(
        "SELECT it.id, it.url, it.url_key, it.source_key, it.title, it.category, it.tags, it.domain,
                it.author_github, se.github_login AS submitted_by,
                ee.github_login AS edited_by,
                {},
                EXISTS (SELECT 1 FROM item_skips s
                        WHERE s.item_id = it.id AND s.editor_id = $2) AS collapsed,
                it.created_at
         FROM items it
         LEFT JOIN users se ON se.id = it.submitted_by
         LEFT JOIN users ee ON ee.id = it.edited_by
         {}
         WHERE it.issue_id = $1
         GROUP BY it.id, se.github_login, ee.github_login
         ORDER BY it.id",
        vote_columns("$2"),
        voter_join("ratings", "item_id", "it"),
    ))
    .bind::<Int4, _>(issue_id)
    .bind::<Int4, _>(editor_id)
    .load(conn)
    .await?)
}

/// Whether the item is in an unpublished issue, i.e. still open for rating.
pub async fn item_is_rateable(conn: &mut Conn, item_id: i32) -> Result<bool> {
    Ok(items::table
        .inner_join(issues::table)
        .filter(items::id.eq(item_id))
        .filter(issues::published.eq(false))
        .count()
        .get_result::<i64>(conn)
        .await?
        > 0)
}

/// Whether the item has votes that count, the ones a URL change would visibly delete.
pub async fn item_has_votes(conn: &mut Conn, item_id: i32) -> Result<bool> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Bool)]
        voted: bool,
    }
    let row: Row = diesel::sql_query(format!(
        "SELECT EXISTS (SELECT 1 FROM ratings r JOIN users voter ON voter.id = r.editor_id
                        WHERE r.item_id = $1 AND {VOTER_COUNTS}) AS voted"
    ))
    .bind::<Int4, _>(item_id)
    .get_result(conn)
    .await?;
    Ok(row.voted)
}

/// What a vote is on.
#[derive(Clone, Copy)]
pub enum VoteOn {
    /// A draft item, in `ratings`.
    Item(i32),
    /// A link of an open PR, in `pr_link_ratings`.
    PrLink(i32),
}

/// Pressing the active verdict again clears it; the other one replaces it. A vote also
/// collapses the entry for the voter, so rated cards get out of the way.
pub async fn toggle_vote(
    conn: &mut Conn,
    on: VoteOn,
    editor_id: i32,
    verdict: Verdict,
) -> Result<()> {
    // Fixed per variant, so safe to put into SQL.
    let (table, skips, col, id) = match on {
        VoteOn::Item(id) => ("ratings", "item_skips", "item_id", id),
        VoteOn::PrLink(id) => ("pr_link_ratings", "pr_link_skips", "pr_link_id", id),
    };
    conn.transaction::<_, anyhow::Error, _>(async |conn| {
        let cleared = diesel::sql_query(format!(
            "DELETE FROM {table} WHERE {col} = $1 AND editor_id = $2 AND verdict = $3"
        ))
        .bind::<Int4, _>(id)
        .bind::<Int4, _>(editor_id)
        .bind::<Text, _>(verdict)
        .execute(conn)
        .await?;
        if cleared == 0 {
            diesel::sql_query(format!(
                "INSERT INTO {table} ({col}, editor_id, verdict) VALUES ($1, $2, $3)
                 ON CONFLICT ({col}, editor_id)
                 DO UPDATE SET verdict = EXCLUDED.verdict, created_at = now()"
            ))
            .bind::<Int4, _>(id)
            .bind::<Int4, _>(editor_id)
            .bind::<Text, _>(verdict)
            .execute(conn)
            .await?;
            diesel::sql_query(format!(
                "INSERT INTO {skips} ({col}, editor_id) VALUES ($1, $2) ON CONFLICT DO NOTHING"
            ))
            .bind::<Int4, _>(id)
            .bind::<Int4, _>(editor_id)
            .execute(conn)
            .await?;
        }
        Ok(())
    })
    .await
}

/// Collapses or expands the item for this editor only. Idempotent, so repeated clicks can't drift.
pub async fn set_item_collapsed(
    conn: &mut Conn,
    item_id: i32,
    editor_id: i32,
    on: bool,
) -> Result<()> {
    let sql = if on {
        "INSERT INTO item_skips (item_id, editor_id) VALUES ($1, $2) ON CONFLICT DO NOTHING"
    } else {
        "DELETE FROM item_skips WHERE item_id = $1 AND editor_id = $2"
    };
    diesel::sql_query(sql)
        .bind::<Int4, _>(item_id)
        .bind::<Int4, _>(editor_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// id, url, url_key, domain, author_github, submitted_by
type RekeyRow = (i32, String, String, String, Option<String>, Option<i32>);

/// Recomputes url_key, domain and (for imported links) the author guess from the stored URL,
/// updating only rows that change. Ids, submitter and ratings are untouched. A row whose new
/// key collides with another link in the same issue is left as is and reported.
pub async fn rekey(conn: &mut Conn) -> Result<String> {
    let rows: Vec<RekeyRow> = items::table
        .select((
            items::id,
            items::url,
            items::url_key,
            items::domain,
            items::author_github,
            items::submitted_by,
        ))
        .load(conn)
        .await?;
    let (mut changed, mut collisions) = (0, Vec::new());
    for (id, url, key, domain, author, submitted_by) in rows {
        let Some(link) = crate::links::parse(&url) else {
            continue;
        };
        // Editors set the author on submissions; only imported links carry a guess.
        let new_author = if submitted_by.is_none() {
            link.author_guess
        } else {
            author.clone()
        };
        if link.key == key && link.domain == domain && new_author == author {
            continue;
        }
        let result = diesel::update(items::table.find(id))
            .set((
                items::url_key.eq(&link.key),
                items::domain.eq(&link.domain),
                items::author_github.eq(&new_author),
            ))
            .execute(conn)
            .await;
        match result {
            Ok(_) => changed += 1,
            Err(diesel::result::Error::DatabaseError(
                diesel::result::DatabaseErrorKind::UniqueViolation,
                _,
            )) => collisions.push(id),
            Err(e) => return Err(e.into()),
        }
    }
    let mut summary = format!("Rekeyed {changed} links.");
    if !collisions.is_empty() {
        summary.push_str(&format!(
            " Left {} unchanged, their new key duplicates another link in the same issue: {collisions:?}",
            collisions.len()
        ));
    }
    Ok(summary)
}

#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = items)]
pub struct Item {
    pub issue_id: i32,
    pub url: String,
    pub url_key: String,
    pub title: String,
    pub category: String,
    pub tags: String,
    pub author_github: Option<String>,
}

/// An item of an unpublished issue; published ones are history and not editable.
pub async fn draft_item(conn: &mut Conn, id: i32) -> Result<Option<Item>> {
    Ok(items::table
        .inner_join(issues::table)
        .filter(items::id.eq(id))
        .filter(issues::published.eq(false))
        .select(Item::as_select())
        .first(conn)
        .await
        .optional()?)
}

pub struct ItemEdit {
    pub url: String,
    pub url_key: String,
    pub domain: String,
    pub title: String,
    pub category: String,
    pub tags: String,
    pub author_github: Option<String>,
}

/// A different link (new url_key) loses its votes: they were cast on the old one.
pub async fn update_item(conn: &mut Conn, id: i32, edit: ItemEdit, editor_id: i32) -> Result<()> {
    conn.transaction::<_, anyhow::Error, _>(async |conn| {
        let old_key: String = items::table
            .find(id)
            .select(items::url_key)
            .for_update()
            .first(conn)
            .await?;
        let new_link = old_key != edit.url_key;
        diesel::update(items::table.find(id))
            .set((
                items::url.eq(edit.url),
                items::url_key.eq(edit.url_key),
                items::domain.eq(edit.domain),
                items::title.eq(edit.title),
                items::category.eq(edit.category),
                items::tags.eq(edit.tags),
                items::author_github.eq(edit.author_github),
                items::edited_by.eq(editor_id),
                items::edited_at.eq(diesel::dsl::now),
            ))
            .execute(conn)
            .await?;
        if new_link {
            diesel::delete(ratings::table.filter(ratings::item_id.eq(id)))
                .execute(conn)
                .await?;
        }
        Ok(())
    })
    .await
}

pub async fn issue(conn: &mut Conn, id: i32) -> Result<Option<Issue>> {
    Ok(issues::table
        .find(id)
        .select(Issue::as_select())
        .first(conn)
        .await
        .optional()?)
}

/// Published issues right before and after `date`.
pub async fn neighbours(
    conn: &mut Conn,
    date: NaiveDate,
) -> Result<(Option<Issue>, Option<Issue>)> {
    let prev = issues::table
        .filter(issues::published.eq(true))
        .filter(issues::date.lt(date))
        .order(issues::date.desc())
        .select(Issue::as_select())
        .first(conn)
        .await
        .optional()?;
    let next = issues::table
        .filter(issues::published.eq(true))
        .filter(issues::date.gt(date))
        .order(issues::date.asc())
        .select(Issue::as_select())
        .first(conn)
        .await
        .optional()?;
    Ok((prev, next))
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = items)]
pub struct IssueItem {
    pub id: i32,
    pub url: String,
    pub title: String,
    pub category: String,
    pub tags: String,
    pub domain: String,
    pub author_github: Option<String>,
    pub url_key: String,
}

pub async fn issue_items(conn: &mut Conn, issue_id: i32) -> Result<Vec<IssueItem>> {
    Ok(items::table
        .filter(items::issue_id.eq(issue_id))
        .filter(items::dropped.eq(false))
        .order(items::id)
        .select(IssueItem::as_select())
        .load(conn)
        .await?)
}

#[derive(QueryableByName)]
pub struct IssueSummary {
    #[diesel(sql_type = Int4)]
    pub id: i32,
    #[diesel(sql_type = Nullable<Int4>)]
    pub number: Option<i32>,
    #[diesel(sql_type = Date)]
    pub date: NaiveDate,
    #[diesel(sql_type = Bool)]
    pub published: bool,
    #[diesel(sql_type = BigInt)]
    pub links: i64,
}

/// Years that have issues, newest first.
pub async fn issue_years(conn: &mut Conn) -> Result<Vec<i32>> {
    #[derive(QueryableByName)]
    struct Y {
        #[diesel(sql_type = Int4)]
        year: i32,
    }
    let rows: Vec<Y> = diesel::sql_query(
        "SELECT DISTINCT extract(year FROM date)::int AS year FROM issues ORDER BY year DESC",
    )
    .load(conn)
    .await?;
    Ok(rows.into_iter().map(|y| y.year).collect())
}

pub async fn issues_in_year(conn: &mut Conn, year: i32) -> Result<Vec<IssueSummary>> {
    let from = NaiveDate::from_ymd_opt(year, 1, 1).unwrap_or_default();
    let to = NaiveDate::from_ymd_opt(year + 1, 1, 1).unwrap_or_default();
    // Date range rather than extract(), so the query can use an index on date.
    Ok(diesel::sql_query(
        "SELECT i.id, i.number, i.date, i.published, count(it.id) FILTER (WHERE NOT it.dropped) AS links
         FROM issues i LEFT JOIN items it ON it.issue_id = i.id
         WHERE i.date >= $1 AND i.date < $2
         GROUP BY i.id
         ORDER BY i.date DESC",
    )
    .bind::<Date, _>(from)
    .bind::<Date, _>(to)
    .load(conn)
    .await?)
}

/// Every category imported links carry, legacy ones included.
pub async fn categories(conn: &mut Conn) -> Result<Vec<String>> {
    Ok(items::table
        .select(items::category)
        .distinct()
        .load(conn)
        .await?)
}

// ---------- item detail ----------

#[derive(Debug, QueryableByName)]
pub struct ItemDetail {
    #[diesel(sql_type = Int4)]
    pub id: i32,
    #[diesel(sql_type = Text)]
    pub url: String,
    #[diesel(sql_type = Text)]
    pub url_key: String,
    #[diesel(sql_type = Text)]
    pub title: String,
    #[diesel(sql_type = Text)]
    pub category: String,
    #[diesel(sql_type = Text)]
    pub tags: String,
    #[diesel(sql_type = Text)]
    pub domain: String,
    #[diesel(sql_type = Nullable<Text>)]
    pub author_github: Option<String>,
    #[diesel(sql_type = Int4)]
    pub issue_id: i32,
    #[diesel(sql_type = Nullable<Int4>)]
    pub issue_number: Option<i32>,
    #[diesel(sql_type = Date)]
    pub issue_date: NaiveDate,
    #[diesel(sql_type = Bool)]
    pub published: bool,
    #[diesel(sql_type = Nullable<Text>)]
    pub submitted_by: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    pub edited_by: Option<String>,
    #[diesel(sql_type = Nullable<Timestamptz>)]
    pub edited_at: Option<chrono::DateTime<chrono::Utc>>,
    #[diesel(sql_type = Nullable<Text>)]
    pub accepted_by: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    pub denied_by: Option<String>,
}

pub async fn item_detail(conn: &mut Conn, id: i32) -> Result<Option<ItemDetail>> {
    Ok(diesel::sql_query(
        "SELECT it.id, it.url, it.url_key, it.title, it.category, it.tags, it.domain, it.author_github,
                i.id AS issue_id, i.number AS issue_number, i.date AS issue_date, i.published,
                se.github_login AS submitted_by, ee.github_login AS edited_by, it.edited_at,
                (SELECT string_agg('@' || e.github_login, ', ' ORDER BY r.created_at) FROM ratings r
                 JOIN users e ON e.id = r.editor_id WHERE r.item_id = it.id AND r.verdict = 'accepted') AS accepted_by,
                (SELECT string_agg('@' || e.github_login, ', ' ORDER BY r.created_at) FROM ratings r
                 JOIN users e ON e.id = r.editor_id WHERE r.item_id = it.id AND r.verdict = 'denied') AS denied_by
         FROM items it
         JOIN issues i ON i.id = it.issue_id
         LEFT JOIN users se ON se.id = it.submitted_by
         LEFT JOIN users ee ON ee.id = it.edited_by
         WHERE it.id = $1",
    )
    .bind::<Int4, _>(id)
    .get_result(conn)
    .await
    .optional()?)
}
