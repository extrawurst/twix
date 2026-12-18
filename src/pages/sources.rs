//! Track record of one domain or GitHub user: what got published, what's in the draft, and
//! which PRs were closed without the link ever being published.

use askama::Template;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use crate::{
    AppError, AppState,
    auth::SignedIn,
    db, page,
    pages::view::{self, Record, Tab, issue_label, item_link},
    store::{self, HistoryBy, HistoryKind, HistoryRow},
};

const LIMIT: i64 = 300;

struct Entry {
    row: HistoryRow,
    /// "#681" linking into the archive, for published and draft links.
    issue: Option<(String, String)>,
}

#[derive(Template)]
#[template(path = "source.html")]
struct SourcePage {
    me: db::User,
    /// Which archive tab this page belongs to.
    tab: &'static str,
    heading: String,
    subtitle: &'static str,
    external: String,
    is_domain: bool,
    tabs: Vec<Tab>,
    entries: Vec<Entry>,
    truncated: bool,
}

#[derive(Deserialize)]
pub struct SourceQuery {
    show: Option<String>,
}

const KINDS: [(HistoryKind, &str); 3] = [
    (HistoryKind::Published, "Published"),
    (HistoryKind::Draft, "In draft"),
    (HistoryKind::Rejected, "Rejected PRs"),
];

pub async fn domain(
    state: State<AppState>,
    me: SignedIn,
    Path(domain): Path<String>,
    q: Query<SourceQuery>,
) -> Result<Response, AppError> {
    if !view::storable(&domain) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let domain = domain.to_lowercase();
    render(state, me, HistoryBy::Domain(&domain), q).await
}

pub async fn github(
    state: State<AppState>,
    me: SignedIn,
    Path(login): Path<String>,
    q: Query<SourceQuery>,
) -> Result<Response, AppError> {
    if !view::storable(&login) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let login = login.trim_start_matches('@').to_lowercase();
    render(state, me, HistoryBy::Login(&login), q).await
}

async fn render(
    State(state): State<AppState>,
    SignedIn(me): SignedIn,
    by: HistoryBy<'_>,
    Query(q): Query<SourceQuery>,
) -> Result<Response, AppError> {
    let kind = q.show.as_deref().and_then(HistoryKind::parse);
    let mut conn = state.pool.get().await?;
    let counts = store::history_counts(&mut conn, by).await?;
    let rows = store::history(&mut conn, by, kind, LIMIT + 1).await?;
    let draft_id = store::current_draft(&mut conn).await?.map(|d| d.id);

    let (base, heading, subtitle, external, is_domain) = match by {
        HistoryBy::Domain(d) => (
            format!("/community/domains/{d}"),
            d.to_string(),
            "Every link from this domain: published, in the draft, or proposed in a closed PR.",
            format!("https://{d}"),
            true,
        ),
        HistoryBy::Login(l) => (
            format!("/community/contributors/{l}"),
            format!("@{l}"),
            "Links this person wrote or submitted via PR: published, in the draft, or closed.",
            format!("https://github.com/{l}"),
            false,
        ),
    };
    let total: i64 = counts.values().sum();
    let count = |n: i64| usize::try_from(n).unwrap_or(0);
    let mut tabs = vec![Tab {
        label: "All",
        href: base.clone(),
        count: count(total),
        active: kind.is_none(),
    }];
    for (k, label) in KINDS {
        tabs.push(Tab {
            label,
            href: format!("{base}?show={k}"),
            count: count(counts.get(&k).copied().unwrap_or(0)),
            active: kind == Some(k),
        });
    }

    let limit = usize::try_from(LIMIT).unwrap_or(usize::MAX);
    let truncated = rows.len() > limit;
    let entries = rows
        .into_iter()
        .take(limit)
        .map(|r| entry(r, draft_id))
        .collect();
    Ok(page(SourcePage {
        me,
        tab: if is_domain { "domains" } else { "contributors" },
        heading,
        subtitle,
        external,
        is_domain,
        tabs,
        entries,
        truncated,
    }))
}

fn entry(r: HistoryRow, draft_id: Option<i32>) -> Entry {
    let issue = match (r.issue_id, r.item_id) {
        (Some(issue), Some(item)) => Some((
            issue_label(r.issue_number, r.date),
            item_link(issue, item, draft_id),
        )),
        _ => None,
    };
    Entry { row: r, issue }
}

// ---------- overviews ----------

const PAGE: i64 = 100;

#[derive(Deserialize)]
pub struct ListQuery {
    q: Option<String>,
    sort: Option<String>,
    page: Option<i64>,
}

impl ListQuery {
    fn search(&self) -> Option<String> {
        self.q
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && view::storable(s))
            .map(|s| s.trim_start_matches('@').to_lowercase())
    }

    fn page(&self) -> i64 {
        self.page.unwrap_or(1).clamp(1, 100_000)
    }
}

/// A sortable column header.
struct Column {
    label: &'static str,
    href: String,
    active: bool,
}

struct Paging {
    page: i64,
    pages: i64,
    prev: Option<String>,
    next: Option<String>,
}

fn columns(
    base: &str,
    search: Option<&str>,
    sorts: &[(&'static str, &'static str)],
    active: &str,
) -> Vec<Column> {
    sorts
        .iter()
        .map(|&(key, label)| Column {
            label,
            href: list_href(base, search, key, 1),
            active: key == active,
        })
        .collect()
}

fn list_href(base: &str, search: Option<&str>, sort: &str, page: i64) -> String {
    #[allow(clippy::expect_used, reason = "a constant, valid URL")]
    let mut url = url::Url::parse("http://x").expect("static url");
    url.set_path(base);
    {
        let mut qp = url.query_pairs_mut();
        if let Some(s) = search {
            qp.append_pair("q", s);
        }
        qp.append_pair("sort", sort);
        if page > 1 {
            qp.append_pair("page", &page.to_string());
        }
    }
    format!("{}?{}", url.path(), url.query().unwrap_or_default())
}

fn paging(base: &str, search: Option<&str>, sort: &str, page: i64, total: i64) -> Paging {
    let pages = ((total + PAGE - 1) / PAGE).max(1);
    Paging {
        page,
        pages,
        prev: (page > 1).then(|| list_href(base, search, sort, page - 1)),
        next: (page < pages).then(|| list_href(base, search, sort, page + 1)),
    }
}

/// "73%" of decided PR proposals that got published, when there were any.
fn rate(published: i64, rejected: i64) -> Option<String> {
    let decided = published + rejected;
    // Rounded down, so 100% means nothing was rejected.
    (decided > 0).then(|| format!("{}%", published * 100 / decided))
}

struct DomainRow {
    domain: String,
    published: i64,
    rejected: i64,
    in_draft: i64,
    authors: i64,
    rate: Option<String>,
    last: Option<String>,
}

#[derive(Template)]
#[template(path = "domains.html")]
struct DomainsPage {
    me: db::User,
    totals: store::ArchiveTotals,
    search: String,
    columns: Vec<Column>,
    rows: Vec<DomainRow>,
    matching: i64,
    paging: Paging,
}

const DOMAIN_SORTS: [(&str, &str); 3] = [
    ("published", "Published"),
    ("rejected", "Rejected PRs"),
    ("recent", "Last published"),
];

pub async fn domains(
    State(state): State<AppState>,
    SignedIn(me): SignedIn,
    Query(q): Query<ListQuery>,
) -> Result<Response, AppError> {
    let search = q.search();
    let (sort_key, sort) = match q.sort.as_deref() {
        Some("rejected") => ("rejected", store::DomainSort::Rejected),
        Some("recent") => ("recent", store::DomainSort::Recent),
        _ => ("published", store::DomainSort::Published),
    };
    let page_no = q.page();
    let mut conn = state.pool.get().await?;
    let totals = store::archive_totals(&mut conn).await?;
    let rows = store::domain_summaries(
        &mut conn,
        search.as_deref(),
        sort,
        PAGE,
        (page_no - 1) * PAGE,
    )
    .await?;
    let matching = rows.first().map_or(0, |r| r.total);
    let base = "/community/domains";
    Ok(page(DomainsPage {
        me,
        totals,
        columns: columns(base, search.as_deref(), &DOMAIN_SORTS, sort_key),
        paging: paging(base, search.as_deref(), sort_key, page_no, matching),
        search: search.clone().unwrap_or_default(),
        matching,
        rows: rows
            .into_iter()
            .map(|r| DomainRow {
                rate: rate(r.published, r.rejected),
                last: r.last_date.map(|d| d.format("%Y-%m").to_string()),
                domain: r.domain,
                published: r.published,
                rejected: r.rejected,
                in_draft: r.in_draft,
                authors: r.authors,
            })
            .collect(),
    }))
}

struct ContributorRow {
    login: String,
    accepted: i64,
    rejected: i64,
    rate: Option<String>,
    authored: i64,
    approved: i64,
}

#[derive(Template)]
#[template(path = "contributors.html")]
struct ContributorsPage {
    me: db::User,
    totals: store::ArchiveTotals,
    search: String,
    columns: Vec<Column>,
    rows: Vec<ContributorRow>,
    matching: i64,
    paging: Paging,
}

const CONTRIBUTOR_SORTS: [(&str, &str); 4] = [
    ("accepted", "Accepted"),
    ("rejected", "Rejected"),
    ("authored", "Authored"),
    ("approved", "Approved"),
];

pub async fn contributors(
    State(state): State<AppState>,
    SignedIn(me): SignedIn,
    Query(q): Query<ListQuery>,
) -> Result<Response, AppError> {
    use store::ContributorSort as S;
    let search = q.search();
    let (sort_key, sort) = match q.sort.as_deref() {
        Some("rejected") => ("rejected", S::Rejected),
        Some("authored") => ("authored", S::Authored),
        Some("approved") => ("approved", S::Approved),
        _ => ("accepted", S::Accepted),
    };
    let page_no = q.page();
    let mut conn = state.pool.get().await?;
    let totals = store::archive_totals(&mut conn).await?;
    let rows = store::contributor_summaries(
        &mut conn,
        search.as_deref(),
        sort,
        PAGE,
        (page_no - 1) * PAGE,
    )
    .await?;
    let matching = rows.first().map_or(0, |r| r.total);
    let base = "/community/contributors";
    Ok(page(ContributorsPage {
        me,
        totals,
        columns: columns(base, search.as_deref(), &CONTRIBUTOR_SORTS, sort_key),
        paging: paging(base, search.as_deref(), sort_key, page_no, matching),
        search: search.clone().unwrap_or_default(),
        matching,
        rows: rows
            .into_iter()
            .map(|r| ContributorRow {
                rate: rate(r.accepted, r.rejected),
                login: r.login,
                accepted: r.accepted,
                rejected: r.rejected,
                authored: r.authored,
                approved: r.approved,
            })
            .collect(),
    }))
}

// ---------- editors ----------

const EDITOR_SORTS: [(&str, &str); 3] = [
    ("approved", "Approved"),
    ("batches", "Batch PRs"),
    ("merged", "Merged"),
];

#[derive(Template)]
#[template(path = "editors.html")]
struct EditorsPage {
    me: db::User,
    totals: store::ArchiveTotals,
    columns: Vec<Column>,
    rows: Vec<store::EditorSummary>,
}

/// Everyone the history counts as an editor, to check that detection.
pub async fn editors(
    State(state): State<AppState>,
    SignedIn(me): SignedIn,
    Query(q): Query<ListQuery>,
) -> Result<Response, AppError> {
    use store::EditorSort as S;
    let (sort_key, sort) = match q.sort.as_deref() {
        Some("batches") => ("batches", S::Batches),
        Some("merged") => ("merged", S::Merged),
        _ => ("approved", S::Approved),
    };
    let mut conn = state.pool.get().await?;
    Ok(page(EditorsPage {
        me,
        totals: store::archive_totals(&mut conn).await?,
        columns: columns("/community/editors", None, &EDITOR_SORTS, sort_key),
        rows: store::editor_summaries(&mut conn, sort).await?,
    }))
}

#[derive(Template)]
#[template(path = "editor.html")]
struct EditorPage {
    me: db::User,
    login: String,
    prs: Vec<store::BatchPr>,
}

/// The batch PRs credited to one editor.
pub async fn editor(
    State(state): State<AppState>,
    SignedIn(me): SignedIn,
    Path(login): Path<String>,
) -> Result<Response, AppError> {
    if !view::storable(&login) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let login = login.trim_start_matches('@').to_lowercase();
    let mut conn = state.pool.get().await?;
    let prs = store::batch_prs(&mut conn, &login).await?;
    Ok(page(EditorPage { me, login, prs }))
}

// ---------- one link ----------

struct Other {
    label: String,
    href: String,
    title: String,
    published: bool,
}

struct PrLine {
    number: i32,
    state: String,
    login: String,
    /// The PR's author when it isn't the commit author (an editor's batch PR).
    in_pr_of: Option<String>,
    merged_by: Option<String>,
    reason: Option<String>,
    bulk: bool,
    date: String,
}

#[derive(Template)]
#[template(path = "item.html")]
struct ItemPage {
    me: db::User,
    item: store::ItemDetail,
    issue_label: String,
    issue_href: String,
    domain_record: Record,
    author_record: Option<Record>,
    origin: Option<store::PrOrigin>,
    others: Vec<Other>,
    prs: Vec<PrLine>,
}

pub async fn item(
    State(state): State<AppState>,
    SignedIn(me): SignedIn,
    Path(id): Path<i32>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let Some(item) = store::item_detail(&mut conn, id).await? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let draft_id = store::current_draft(&mut conn).await?.map(|d| d.id);
    let key = std::slice::from_ref(&item.url_key);
    // Counts include this link itself, unless it's still in the draft.
    let in_draft = i64::from(!item.published);
    let (domain_record, author_record) = view::records(
        &mut conn,
        &item.domain,
        item.author_github.as_deref(),
        in_draft,
    )
    .await?;
    let origin = store::pr_origins(&mut conn, key)
        .await?
        .remove(&item.url_key);
    let others = store::find_by_keys(&mut conn, key)
        .await?
        .into_iter()
        .filter(|s| s.item_id != item.id)
        .map(|s| Other {
            label: issue_label(s.number, s.date),
            href: format!("/community/items/{}", s.item_id),
            title: s.title,
            published: s.published,
        })
        .collect();
    let prs = store::pr_events(&mut conn, &item.url_key)
        .await?
        .into_iter()
        .map(|p| PrLine {
            in_pr_of: (p.pr_author != p.github_login && !p.pr_author.is_empty())
                .then_some(p.pr_author),
            number: p.pr_number,
            state: p.pr_state.as_str().to_lowercase(),
            login: p.github_login,
            merged_by: p.merged_by,
            reason: p.reason,
            bulk: p.bulk,
            date: p.date.format("%Y-%m-%d").to_string(),
        })
        .collect();
    Ok(page(ItemPage {
        me,
        issue_label: issue_label(item.issue_number, item.issue_date),
        issue_href: item_link(item.issue_id, item.id, draft_id),
        domain_record,
        author_record,
        origin,
        others,
        prs,
        item,
    }))
}
