//! Draft list, rating, and the check-then-add submission flow.

use std::collections::{HashMap, HashSet};

use askama::Template;
use axum::{
    Form,
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;

use crate::{
    AppError, AppState,
    auth::{CanEdit, SignedIn},
    db, fetch, links, page,
    store::{self, Seen, StatsBy, VoteOn},
    twir::CATEGORIES,
    view::{self, IssueLink, Record, Tab, issue_label, item_link, record},
};

// ---------- draft list ----------

struct ItemView {
    row: store::DraftItem,
    domain_record: Record,
    author_record: Record,
    earlier: Vec<IssueLink>,
    via: Option<store::PrOrigin>,
    /// Every suggester with their track record, first proposer first.
    submitters: Vec<(String, store::SubmitterStats)>,
    /// When it was proposed: added here, or its PR opened. None for plain repo imports,
    /// whose only date would be the import run.
    when: Option<Stamp>,
}

impl ItemView {
    fn approver(&self) -> Option<&str> {
        self.via.as_ref().and_then(|v| v.approver.as_deref())
    }
}

/// A link an open this-week-in-rust PR proposes; not in the draft until the PR is merged.
struct PrLinkView {
    row: store::OpenPrLink,
    /// Earlier proposals of this link whose PR was rejected.
    rejected_before: Vec<store::Rejection>,
    domain_record: Record,
    author_record: Record,
    earlier: Vec<IssueLink>,
    /// The same link was already added to the draft some other way.
    in_draft: bool,
}

struct PrGroup {
    number: i32,
    title: String,
    author: String,
    record: store::SubmitterStats,
    opened: Stamp,
    /// The already published issue this PR still adds to.
    stale_for: Option<String>,
    links: Vec<PrLinkView>,
}

impl PrGroup {
    /// Collapsed once all its links are; a link added later opens the card again.
    fn collapsed(&self) -> bool {
        self.links.iter().all(|l| l.row.collapsed)
    }
}

/// Draft list filters.
#[derive(Clone, Copy, PartialEq)]
enum Filter {
    All,
    Unrated,
    Accepted,
    Denied,
}

impl Filter {
    const ALL: [Filter; 4] = [
        Filter::All,
        Filter::Unrated,
        Filter::Accepted,
        Filter::Denied,
    ];

    fn parse(s: Option<&str>) -> Self {
        match s {
            Some("unrated") => Self::Unrated,
            Some("accepted") => Self::Accepted,
            Some("denied") => Self::Denied,
            _ => Self::All,
        }
    }

    fn href(self) -> &'static str {
        match self {
            Self::All => "/community",
            Self::Unrated => "/community?filter=unrated",
            Self::Accepted => "/community?filter=accepted",
            Self::Denied => "/community?filter=denied",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Unrated => "Not rated by me",
            Self::Accepted => "Accepted",
            Self::Denied => "Denied",
        }
    }

    fn empty_text(self) -> &'static str {
        match self {
            Self::All => "No links in this draft yet.",
            Self::Unrated => "You have rated everything.",
            Self::Accepted => "Nothing accepted yet.",
            Self::Denied => "Nothing denied.",
        }
    }

    fn matches(
        self,
        mine: Option<store::Verdict>,
        accepted: Option<&str>,
        denied: Option<&str>,
    ) -> bool {
        match self {
            Self::All => true,
            Self::Unrated => mine.is_none(),
            // Accepted by someone and denied by nobody.
            Self::Accepted => accepted.is_some() && denied.is_none(),
            Self::Denied => denied.is_some(),
        }
    }
}

#[derive(Template)]
#[template(path = "index.html")]
struct IndexPage {
    me: db::User,
    issue: Option<String>,
    tabs: Vec<Tab>,
    empty_text: &'static str,
    items: Vec<ItemView>,
    open_prs: Vec<PrGroup>,
    /// ("4 min ago", exact time); None before the first sync since startup.
    synced: Option<(String, String)>,
    /// PRs editors closed from here lately, newest first.
    closed: Vec<store::PrClosure>,
    /// The app is installed on the repo with PR write access, so closing can work.
    can_close: bool,
    /// The draft's section PR and how long ago it was last updated.
    section_pr: Option<(store::SectionPr, String)>,
    section_state: Option<store::PrState>,
    /// An editor's own community PR made on GitHub for this draft.
    editorial: Option<crate::open_prs::EditorialPr>,
    /// A community PR is open (or ours merged), so votes can't change.
    voting_locked: bool,
    /// There's a draft and the app may write contents and PRs.
    can_open_section: bool,
    back: &'static str,
}

#[derive(Deserialize)]
pub struct ListQuery {
    filter: Option<String>,
}

pub async fn index(
    State(state): State<AppState>,
    SignedIn(me): SignedIn,
    Query(q): Query<ListQuery>,
) -> Result<Response, AppError> {
    let mut filter = Filter::parse(q.filter.as_deref());
    // Readers never rate, so "not rated by me" would just mirror "All".
    if !me.can_edit() && filter == Filter::Unrated {
        filter = Filter::All;
    }
    let mut conn = state.pool.get().await?;
    let draft = store::current_draft(&mut conn).await?;
    // Open PRs still show without a draft: some may be left over from the published issue.
    let draft_id = draft.as_ref().map(|d| d.id);
    let rows = match draft_id {
        Some(id) => store::draft_items(&mut conn, id, me.id).await?,
        None => Vec::new(),
    };
    let pr_rows = store::open_pr_links(&mut conn, me.id).await?;
    let week_ago = chrono::Utc::now() - chrono::TimeDelta::days(7);
    let closed = store::pr_closures(&mut conn, week_ago, None).await?;
    let app = crate::github_app::load(&mut conn).await?;
    let can_close = app
        .as_ref()
        .is_some_and(|d| d.allows(&crate::github_app::CLOSE_PRS));
    let can_open_section = draft_id.is_some()
        && app
            .as_ref()
            .is_some_and(|d| d.allows(&crate::github_app::OPEN_SECTION_PR));
    let section_pr = match draft_id {
        Some(id) => store::section_pr(&mut conn, id).await?.map(|s| {
            let updated = ago(chrono::Utc::now() - s.updated_at);
            (s, updated)
        }),
        None => None,
    };
    let section_state = section_pr.as_ref().map(|(s, _)| s.state);
    let editorial = draft
        .as_ref()
        .and_then(|d| state.open_prs.editorial_for(&d.source_file));
    let voting_locked =
        editorial.is_some() || section_pr.as_ref().is_some_and(|(s, _)| s.locks_voting());
    let mut lookups = Lookups::load(&mut conn, &rows, &pr_rows, draft_id).await?;

    let tabs = Filter::ALL
        .iter()
        .filter(|&&f| me.can_edit() || f != Filter::Unrated)
        .map(|&f| Tab {
            label: f.label(),
            href: f.href().into(),
            count: rows
                .iter()
                .filter(|r| f.matches(r.mine, r.accepted_by.as_deref(), r.denied_by.as_deref()))
                .count()
                + pr_rows
                    .iter()
                    .filter(|r| f.matches(r.mine, r.accepted_by.as_deref(), r.denied_by.as_deref()))
                    .count(),
            active: f == filter,
        })
        .collect();

    let mut items: Vec<ItemView> = rows
        .into_iter()
        .filter(|r| filter.matches(r.mine, r.accepted_by.as_deref(), r.denied_by.as_deref()))
        .map(|r| lookups.item_view(r))
        .collect();
    // Newest first; undated repo imports last.
    items.sort_by_key(|i| std::cmp::Reverse(i.when.as_ref().map(|w| w.at)));
    let pr_links: Vec<PrLinkView> = pr_rows
        .into_iter()
        .filter(|r| filter.matches(r.mine, r.accepted_by.as_deref(), r.denied_by.as_deref()))
        .map(|r| lookups.pr_link_view(r))
        .collect();
    let mut open_prs = lookups.group_by_pr(pr_links);
    open_prs.sort_by_key(|g| std::cmp::Reverse(g.opened.at));
    crate::open_prs::refresh_if_stale(&state);
    let synced = state.open_prs.checked().map(|t| {
        (
            ago(chrono::Utc::now() - t),
            t.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        )
    });
    Ok(page(IndexPage {
        issue: draft.map(|d| issue_label(d.number, d.date)),
        tabs,
        empty_text: filter.empty_text(),
        items,
        open_prs,
        synced,
        closed,
        can_close,
        section_pr,
        section_state,
        editorial,
        voting_locked,
        can_open_section,
        back: filter.href(),
        me,
    }))
}

/// What the draft list shows next to each link, looked up once for all of them.
struct Lookups {
    domain_stats: HashMap<String, store::Stats>,
    author_stats: HashMap<String, store::Stats>,
    origins: HashMap<String, store::PrOrigin>,
    rejected_before: HashMap<String, Vec<store::Rejection>>,
    /// Other issues each link was in.
    earlier: HashMap<String, Vec<IssueLink>>,
    /// Keys of links already in the draft.
    in_draft: HashSet<String>,
    submitters: HashMap<String, store::SubmitterStats>,
}

impl Lookups {
    async fn load(
        conn: &mut store::Conn,
        rows: &[store::DraftItem],
        pr_rows: &[store::OpenPrLink],
        draft_id: Option<i32>,
    ) -> anyhow::Result<Self> {
        let domains: Vec<String> = rows
            .iter()
            .map(|r| r.domain.clone())
            .chain(pr_rows.iter().map(|r| r.domain.clone()))
            .collect();
        let authors: Vec<String> = rows
            .iter()
            .filter_map(|r| r.author_github.clone())
            .chain(pr_rows.iter().filter_map(|r| r.author_github.clone()))
            .collect();
        let keys: Vec<String> = rows
            .iter()
            .map(|r| r.url_key.clone())
            .chain(pr_rows.iter().map(|r| r.url_key.clone()))
            .collect();
        let domain_stats = store::stats(conn, StatsBy::Domain, &domains).await?;
        let author_stats = store::stats(conn, StatsBy::Author, &authors).await?;
        let origins = store::pr_origins(conn, &keys).await?;
        let mut rejected_before: HashMap<String, Vec<store::Rejection>> = HashMap::new();
        for r in store::rejections(conn, &keys).await? {
            rejected_before
                .entry(r.url_key.clone())
                .or_default()
                .push(r);
        }
        let mut earlier: HashMap<String, Vec<IssueLink>> = HashMap::new();
        let mut in_draft = HashSet::new();
        for seen in store::find_by_keys(conn, &keys).await? {
            if Some(seen.issue_id) == draft_id {
                in_draft.insert(seen.url_key.clone());
            } else {
                let link = IssueLink {
                    label: issue_label(seen.number, seen.date),
                    url: item_link(seen.issue_id, seen.item_id, draft_id),
                };
                earlier.entry(seen.url_key).or_default().push(link);
            }
        }
        let logins: Vec<String> = origins
            .values()
            .flat_map(|o| o.submitters.iter().cloned())
            .chain(pr_rows.iter().map(|r| r.pr_author.clone()))
            .collect();
        let submitters = store::submitter_stats(conn, &logins).await?;
        Ok(Self {
            domain_stats,
            author_stats,
            origins,
            rejected_before,
            earlier,
            in_draft,
            submitters,
        })
    }

    fn submitter(&self, login: &str) -> store::SubmitterStats {
        self.submitters.get(login).cloned().unwrap_or_default()
    }

    fn earlier(&self, key: &str) -> Vec<IssueLink> {
        self.earlier.get(key).cloned().unwrap_or_default()
    }

    fn item_view(&mut self, r: store::DraftItem) -> ItemView {
        let via = self.origins.remove(&r.url_key);
        let when = if r.submitted_by.is_some() {
            Some(r.created_at)
        } else {
            via.as_ref().and_then(|v| v.proposed_at)
        };
        ItemView {
            when: when.map(Stamp::of),
            domain_record: record(self.domain_stats.get(&r.domain), 1),
            author_record: record(
                r.author_github
                    .as_ref()
                    .and_then(|a| self.author_stats.get(a)),
                1,
            ),
            earlier: self.earlier(&r.url_key),
            submitters: via
                .iter()
                .flat_map(|v| &v.submitters)
                .map(|l| (l.clone(), self.submitter(l)))
                .collect(),
            via,
            row: r,
        }
    }

    fn pr_link_view(&mut self, r: store::OpenPrLink) -> PrLinkView {
        PrLinkView {
            domain_record: record(self.domain_stats.get(&r.domain), 0),
            author_record: record(
                r.author_github
                    .as_ref()
                    .and_then(|a| self.author_stats.get(a)),
                0,
            ),
            earlier: self.earlier(&r.url_key),
            in_draft: self.in_draft.contains(&r.url_key),
            rejected_before: self.rejected_before.remove(&r.url_key).unwrap_or_default(),
            row: r,
        }
    }

    /// `links` are ordered by PR, so each PR's links are adjacent.
    fn group_by_pr(&self, links: Vec<PrLinkView>) -> Vec<PrGroup> {
        let mut groups: Vec<PrGroup> = Vec::new();
        for view in links {
            let r = &view.row;
            match groups.last_mut() {
                Some(g) if g.number == r.pr_number => g.links.push(view),
                _ => groups.push(PrGroup {
                    number: r.pr_number,
                    title: r.pr_title.clone(),
                    author: r.pr_author.clone(),
                    record: self.submitter(&r.pr_author),
                    opened: Stamp::of(r.pr_created_at),
                    stale_for: r.stale_for.clone(),
                    links: vec![view],
                }),
            }
        }
        groups
    }
}

pub fn ago(d: chrono::TimeDelta) -> String {
    let plural = |n: i64, unit: &str| format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" });
    match d.num_seconds() {
        s if s < 60 => "seconds ago".into(),
        s if s < 3600 => format!("{} min ago", s / 60),
        s if s < 86400 => plural(s / 3600, "hour"),
        s => plural(s / 86400, "day"),
    }
}

/// A card's time: relative, with the exact UTC time on hover or tap.
pub struct Stamp {
    at: chrono::DateTime<chrono::Utc>,
    pub ago: String,
    pub exact: String,
}

impl Stamp {
    fn of(t: chrono::DateTime<chrono::Utc>) -> Self {
        Self {
            at: t,
            ago: ago(chrono::Utc::now() - t),
            exact: t.format("%Y-%m-%d %H:%M UTC").to_string(),
        }
    }
}

#[derive(Deserialize)]
pub struct RateForm {
    verdict: store::Verdict,
    back: Option<String>,
}

impl RateForm {
    fn redirect(&self, anchor: &str) -> Response {
        back_to(self.back.as_deref(), anchor)
    }
}

#[derive(Deserialize)]
pub struct CollapseForm {
    /// The state wanted, not a toggle, so a double click can't flip it back.
    collapse: bool,
    /// Only the no-JS form sends it; the script's background save gets a 204.
    back: Option<String>,
}

impl CollapseForm {
    fn respond(&self, anchor: &str) -> Response {
        match &self.back {
            Some(b) => back_to(Some(b), anchor),
            None => axum::http::StatusCode::NO_CONTENT.into_response(),
        }
    }
}

/// Back to the draft page at `anchor`; only local paths, so it can't redirect off-site.
fn back_to(back: Option<&str>, anchor: &str) -> Response {
    let back = back
        .filter(|b| {
            b.starts_with('/')
                && !b.starts_with("//")
                && !b.contains(|c: char| c == '\\' || c.is_control())
        })
        .unwrap_or("/community");
    Redirect::to(&format!("{back}#{anchor}")).into_response()
}

/// The PR locking the draft's voting right now: our section PR, or an editor's own one.
async fn voting_locked_by(state: &AppState, conn: &mut store::Conn) -> anyhow::Result<Option<i32>> {
    let Some(draft) = store::current_draft(conn).await? else {
        return Ok(None);
    };
    if let Some(e) = state.open_prs.editorial_for(&draft.source_file) {
        return Ok(Some(e.number));
    }
    Ok(store::section_pr(conn, draft.id)
        .await?
        .filter(store::SectionPr::locks_voting)
        .map(|s| s.pr_number))
}

fn voting_closed(pr: i32) -> Response {
    (
        axum::http::StatusCode::CONFLICT,
        format!("Voting is closed while community PR #{pr} is open or merged."),
    )
        .into_response()
}

pub async fn rate_pr_link(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Path(id): Path<i32>,
    Form(form): Form<RateForm>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    if let Some(pr) = voting_locked_by(&state, &mut conn).await? {
        return Ok(voting_closed(pr));
    }
    // Closed or merged PRs are history: their votes stay as they were.
    if store::pr_link_is_open(&mut conn, id).await? {
        store::toggle_vote(&mut conn, VoteOn::PrLink(id), editor.id, form.verdict).await?;
    }
    Ok(form.redirect(&format!("pr-link-{id}")))
}

pub async fn rate(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Path(id): Path<i32>,
    Form(form): Form<RateForm>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    if let Some(pr) = voting_locked_by(&state, &mut conn).await? {
        return Ok(voting_closed(pr));
    }
    if store::item_is_rateable(&mut conn, id).await? {
        store::toggle_vote(&mut conn, VoteOn::Item(id), editor.id, form.verdict).await?;
    }
    Ok(form.redirect(&format!("item-{id}")))
}

/// Private to the editor, so it works even while voting is locked.
pub async fn collapse(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Path(id): Path<i32>,
    Form(form): Form<CollapseForm>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    store::set_item_collapsed(&mut conn, id, editor.id, form.collapse).await?;
    Ok(form.respond(&format!("item-{id}")))
}

/// A whole PR card: all its open links.
pub async fn collapse_pr(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Path(number): Path<i32>,
    Form(form): Form<CollapseForm>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    store::set_pr_collapsed(&mut conn, number, editor.id, form.collapse).await?;
    Ok(form.respond(&format!("pr-{number}")))
}

// ---------- submission ----------

const BAD_URL: &str = "That is not a valid http(s) URL.";

#[derive(Deserialize, Default)]
pub struct SubmitForm {
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    tags: String,
    #[serde(default)]
    author: String,
    /// Set when the editor confirmed adding a link that was published before.
    force: Option<String>,
}

impl SubmitForm {
    /// The author's handle without "@", lowercased; None if left empty.
    fn author(&self) -> Option<String> {
        let a = self.author.trim().trim_start_matches('@').to_lowercase();
        (!a.is_empty()).then_some(a)
    }

    /// The parsed link, or why the form can't be saved. `legacy` is an extra allowed category.
    fn validate(&self, legacy: Option<&str>) -> Result<links::Link, &'static str> {
        let link = links::parse(&self.url).ok_or(BAD_URL)?;
        if !CATEGORIES.contains(&self.category.as_str()) && legacy != Some(self.category.as_str()) {
            return Err("Pick a category.");
        }
        if self.title.trim().is_empty() {
            return Err("A title is required.");
        }
        if [&self.title, &self.tags, &self.author]
            .iter()
            .any(|s| !view::storable(s))
        {
            return Err("Remove the control characters from the form.");
        }
        Ok(link)
    }
}

struct SeenView {
    issue: String,
    url: String,
    category: String,
    title: String,
    denied: bool,
}

/// Result of checking a URL, rendered on its own for the live check and inside the page
/// for the no-JS flow.
#[derive(Template)]
#[template(path = "check.html")]
struct CheckFragment {
    form: SubmitForm,
    original: String,
    redirected: bool,
    fetch_error: Option<String>,
    in_draft: Option<SeenView>,
    earlier: Vec<SeenView>,
    /// Closed this-week-in-rust PRs that proposed the link before.
    rejections: Vec<store::Rejection>,
    /// Open PRs that already propose the link.
    open_prs: Vec<store::OpenPrRef>,
    domain: String,
    domain_record: Record,
    author_record: Option<Record>,
    suggestion: String,
    no_draft: bool,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "submit.html")]
struct SubmitPage {
    me: db::User,
    url: String,
    error: Option<String>,
    check_html: Option<String>,
}

#[derive(Deserialize)]
pub struct CheckQuery {
    #[serde(default)]
    url: String,
}

fn seen_view(s: &Seen, draft_id: Option<i32>) -> SeenView {
    SeenView {
        issue: if s.published {
            issue_label(s.number, s.date)
        } else {
            format!("draft {}", issue_label(s.number, s.date))
        },
        url: item_link(s.issue_id, s.item_id, draft_id),
        category: s.category.clone(),
        title: s.title.clone(),
        denied: s.denied,
    }
}

/// Resolves the link and gathers duplicates, track record and a category suggestion; None if
/// the URL doesn't parse. Values the editor already entered in `prev` win over fetched ones.
async fn check(state: &AppState, prev: SubmitForm) -> Result<Option<CheckFragment>, AppError> {
    let Some(input) = links::parse(&prev.url) else {
        return Ok(None);
    };
    let fetched = fetch::fetch(&state.link_client, &input.url).await;
    let resolved = fetched
        .final_url
        .as_deref()
        .and_then(links::parse)
        .unwrap_or_else(|| input.clone());

    let mut conn = state.pool.get().await?;
    let draft = store::current_draft(&mut conn).await?;
    let draft_id = draft.as_ref().map(|d| d.id);
    let mut keys = vec![input.key.clone()];
    if resolved.key != input.key {
        keys.push(resolved.key.clone());
    }
    let seen = store::find_by_keys(&mut conn, &keys).await?;
    let rejections = store::rejections(&mut conn, &keys).await?;
    let mut open_prs = Vec::new();
    for k in &keys {
        open_prs.extend(store::open_prs_for_key(&mut conn, k).await?);
    }
    let in_draft = seen
        .iter()
        .find(|s| Some(s.issue_id) == draft_id)
        .map(|s| seen_view(s, draft_id));
    let earlier = seen
        .iter()
        .filter(|s| Some(s.issue_id) != draft_id)
        .map(|s| seen_view(s, draft_id))
        .collect();

    let author = prev.author().or_else(|| resolved.author_guess.clone());
    let title = match prev.title.trim() {
        "" => fetched.title.clone().unwrap_or_default(),
        t => t.to_string(),
    };
    let (domain_record, author_record) =
        view::records(&mut conn, &resolved.domain, author.as_deref(), 0).await?;
    let suggestion = crate::suggest::suggest(
        &mut conn,
        author.as_deref(),
        &resolved.domain,
        &title,
        &resolved.url,
    )
    .await?;
    let category = if CATEGORIES.contains(&prev.category.as_str()) {
        prev.category
    } else {
        suggestion.category.to_string()
    };

    Ok(Some(CheckFragment {
        original: input.url.clone(),
        redirected: resolved.key != input.key,
        fetch_error: fetched.error,
        in_draft,
        earlier,
        rejections,
        open_prs,
        domain_record,
        domain: resolved.domain,
        author_record,
        suggestion: format!("{} ({})", suggestion.category, suggestion.reason),
        no_draft: draft.is_none(),
        error: None,
        form: SubmitForm {
            url: resolved.url,
            title,
            category,
            tags: prev.tags,
            author: author.unwrap_or_default(),
            force: None,
        },
    }))
}

/// Full page; with `?url=` it already contains the check (the no-JS path).
pub async fn submit_form(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Query(q): Query<CheckQuery>,
) -> Result<Response, AppError> {
    let mut p = SubmitPage {
        me: editor,
        url: q.url.clone(),
        error: None,
        check_html: None,
    };
    if !q.url.trim().is_empty() {
        let form = SubmitForm {
            url: q.url,
            ..Default::default()
        };
        match check(&state, form).await? {
            Some(fragment) => p.check_html = Some(fragment.render()?),
            None => p.error = Some(BAD_URL.into()),
        }
    }
    Ok(page(p))
}

/// The live check: just the fragment, swapped in by static/app.js.
pub async fn submit_check(
    State(state): State<AppState>,
    CanEdit(_): CanEdit,
    Query(q): Query<CheckQuery>,
) -> Result<Response, AppError> {
    let form = SubmitForm {
        url: q.url,
        ..Default::default()
    };
    let html = match check(&state, form).await? {
        Some(fragment) => fragment.render()?,
        None => format!("<p class=\"notice error\">{BAD_URL}</p>"),
    };
    Ok(axum::response::Html(html).into_response())
}

pub async fn submit_create(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Form(form): Form<SubmitForm>,
) -> Result<Response, AppError> {
    // Validation failures re-render the page with the editor's input kept.
    let invalid = async |form: SubmitForm, msg: &str| -> Result<Response, AppError> {
        let url = form.url.clone();
        let check_html = match check(&state, form).await? {
            Some(mut fragment) => {
                fragment.error = Some(msg.into());
                Some(fragment.render()?)
            }
            None => None,
        };
        Ok(page(SubmitPage {
            me: editor.clone(),
            url,
            error: check_html.is_none().then(|| msg.to_string()),
            check_html,
        }))
    };

    let link = match form.validate(None) {
        Ok(link) => link,
        Err(msg) => return invalid(form, msg).await,
    };
    let mut conn = state.pool.get().await?;
    let Some(draft) = store::current_draft(&mut conn).await? else {
        return invalid(form, "There is no draft issue yet. Run the import first.").await;
    };
    // Re-checked here: the check may be stale, or skipped entirely.
    let seen = store::find_by_keys(&mut conn, std::slice::from_ref(&link.key)).await?;
    if seen.iter().any(|s| s.issue_id == draft.id) {
        return invalid(form, "This link is already in the draft.").await;
    }
    if !seen.is_empty() && form.force.is_none() {
        return invalid(
            form,
            "This link was published before. Tick “add anyway” to add it again.",
        )
        .await;
    }

    let new = store::NewItem {
        issue_id: draft.id,
        url: link.url,
        source_key: Some(link.key.clone()),
        url_key: link.key,
        domain: link.domain,
        title: form.title.trim().to_string(),
        tags: form.tags.trim().to_string(),
        author_github: form.author(),
        category: form.category.clone(),
        submitted_by: Some(editor.id),
    };
    let id = match store::insert_item(&mut conn, &new).await {
        Ok(id) => id,
        // Lost a race with someone adding the same link.
        Err(e) if store::is_unique_violation(&e) => {
            return invalid(form, "This link is already in the draft.").await;
        }
        Err(e) => return Err(e.into()),
    };
    tracing::info!(by = %editor.github_login, id, "link submitted");
    Ok(Redirect::to(&format!("/community#item-{id}")).into_response())
}

// ---------- editing ----------

#[derive(Template)]
#[template(path = "edit.html")]
struct EditPage {
    me: db::User,
    /// Where the form posts and where Cancel goes.
    action: String,
    back: String,
    /// A contributor PR's link: its URL can't change, PRs are matched by it.
    url_fixed: bool,
    form: SubmitForm,
    error: Option<String>,
}

pub async fn edit_form(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Path(id): Path<i32>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let Some(item) = store::draft_item(&mut conn, id).await? else {
        return Ok(Redirect::to("/community").into_response());
    };
    Ok(page(EditPage {
        me: editor,
        action: format!("/community/items/{id}/edit"),
        back: format!("/community#item-{id}"),
        url_fixed: false,
        form: SubmitForm {
            url: item.url,
            title: item.title,
            category: item.category,
            tags: item.tags,
            author: item.author_github.unwrap_or_default(),
            force: None,
        },
        error: None,
    }))
}

pub async fn edit_save(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Path(id): Path<i32>,
    Form(form): Form<SubmitForm>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let Some(item) = store::draft_item(&mut conn, id).await? else {
        return Ok(Redirect::to("/community").into_response());
    };
    let invalid = |form: SubmitForm, msg: &str| {
        page(EditPage {
            me: editor.clone(),
            action: format!("/community/items/{id}/edit"),
            back: format!("/community#item-{id}"),
            url_fixed: false,
            form,
            error: Some(msg.into()),
        })
    };

    // Imported items may carry legacy categories; keep those unless changed.
    let link = match form.validate(Some(&item.category)) {
        Ok(link) => link,
        Err(msg) => return Ok(invalid(form, msg)),
    };
    if link.key != item.url_key {
        let seen = store::find_by_keys(&mut conn, std::slice::from_ref(&link.key)).await?;
        if seen.iter().any(|s| s.issue_id == item.issue_id) {
            return Ok(invalid(
                form,
                "That URL is already another link in this draft.",
            ));
        }
    }

    let edit = store::ItemEdit {
        url: link.url,
        url_key: link.key,
        domain: link.domain,
        title: form.title.trim().to_string(),
        tags: form.tags.trim().to_string(),
        author_github: form.author(),
        category: form.category.clone(),
    };
    match store::update_item(&mut conn, id, edit, editor.id).await {
        Ok(()) => {}
        // Lost a race with someone adding or editing to the same URL.
        Err(e) if store::is_unique_violation(&e) => {
            return Ok(invalid(
                form,
                "That URL is already another link in this draft.",
            ));
        }
        Err(e) => return Err(e.into()),
    }
    tracing::info!(by = %editor.github_login, id, "link edited");
    Ok(Redirect::to(&format!("/community#item-{id}")).into_response())
}

/// Edits a contributor PR's link before it's exported; the section PR writes the edited line.
pub async fn pr_link_edit_form(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Path(id): Path<i32>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let Some(link) = store::open_pr_link(&mut conn, id).await? else {
        return Ok(Redirect::to("/community").into_response());
    };
    Ok(page(EditPage {
        me: editor,
        action: format!("/community/pr-links/{id}/edit"),
        back: format!("/community#pr-link-{id}"),
        url_fixed: true,
        form: SubmitForm {
            url: link.url,
            title: link.title,
            category: link.category,
            tags: link.tags,
            author: link.author_github.unwrap_or_default(),
            force: None,
        },
        error: None,
    }))
}

pub async fn pr_link_edit_save(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Path(id): Path<i32>,
    Form(mut form): Form<SubmitForm>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let Some(link) = store::open_pr_link(&mut conn, id).await? else {
        return Ok(Redirect::to("/community").into_response());
    };
    form.url.clone_from(&link.url);
    if let Err(msg) = form.validate(Some(&link.category)) {
        return Ok(page(EditPage {
            me: editor,
            action: format!("/community/pr-links/{id}/edit"),
            back: format!("/community#pr-link-{id}"),
            url_fixed: true,
            form,
            error: Some(msg.into()),
        }));
    }
    let edit = store::PrLinkEdit {
        url: link.url,
        title: form.title.trim().to_string(),
        category: form.category.clone(),
        tags: form.tags.trim().to_string(),
        author_github: form.author(),
    };
    store::update_pr_link(&mut conn, id, &edit, editor.id).await?;
    tracing::info!(by = %editor.github_login, id, "PR link edited");
    Ok(Redirect::to(&format!("/community#pr-link-{id}")).into_response())
}

#[cfg(test)]
mod tests {
    use super::{ago, back_to};
    use chrono::TimeDelta;

    #[test]
    fn back_to_stays_on_site() {
        let to = |back| {
            let r = back_to(back, "item-1");
            r.headers()["location"].to_str().unwrap().to_owned()
        };
        assert_eq!(
            to(Some("/community?f=unrated")),
            "/community?f=unrated#item-1"
        );
        for bad in [
            None,
            Some("https://evil.example"),
            Some("//evil.example"),
            Some("/\\evil"),
            Some("/a\nb"),
        ] {
            assert_eq!(to(bad), "/community#item-1", "{bad:?}");
        }
    }

    #[test]
    fn ago_picks_the_largest_whole_unit() {
        for (secs, want) in [
            (0, "seconds ago"),
            (59, "seconds ago"),
            (60, "1 min ago"),
            (3599, "59 min ago"),
            (3600, "1 hour ago"),
            (2 * 3600, "2 hours ago"),
            (86399, "23 hours ago"),
            (86400, "1 day ago"),
            (3 * 86400, "3 days ago"),
        ] {
            assert_eq!(ago(TimeDelta::seconds(secs)), want, "{secs}s");
        }
    }
}
