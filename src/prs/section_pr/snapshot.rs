//! What the database knows: the links and contributor PRs that make up the section.

use std::collections::HashSet;

use chrono::{DateTime, Utc};

use crate::{
    AppState,
    github::app::{Diagnosis, OPEN_SECTION_PR},
    github::{self},
    store, twir,
    twir::export,
};

/// Where an exported link's votes live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// A draft item.
    Item(i32),
    /// A link in a contributor PR that's still open.
    PrLink(i32),
}

/// A link that goes into the export: a draft item or a link of an open contributor PR.
#[derive(Debug, Clone)]
pub struct Link {
    pub source: Source,
    /// Its url_key and, if an edit changed that, the key it came in with.
    pub keys: Vec<String>,
    pub category: String,
    pub tags: String,
    pub title: String,
    pub url: String,
    /// Someone's ✓ already counts on it.
    pub approved: bool,
}

/// An open contributor PR and the keys of all its links.
#[derive(Debug, Clone)]
pub struct ContributorPr {
    pub number: i32,
    pub login: String,
    pub keys: Vec<String>,
}

impl Link {
    pub fn entry(&self) -> export::Entry<'_> {
        export::Entry {
            category: &self.category,
            tags: &self.tags,
            title: &self.title,
            url: &self.url,
        }
    }
}

/// Everything the PR is built from, read from the database before any GitHub call.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub issue_id: i32,
    pub number: i32,
    /// File name in `draft/`.
    pub file: String,
    /// In the export's order.
    pub links: Vec<Link>,
    /// Keys of every draft item and open PR link, denied ones included.
    pub known: HashSet<String>,
    /// Where the branch is pushed.
    pub target: Target,
    /// The recorded section PR for this issue, while it's open.
    pub open_section_pr: Option<i32>,
    /// The branch head last pushed there from here, if any.
    pub pushed_head: Option<String>,
    /// Open contributor PRs, by number.
    pub prs: Vec<ContributorPr>,
    /// When the links were read, by the database's clock.
    pub taken_at: DateTime<Utc>,
}

impl Snapshot {
    pub fn branch(&self) -> String {
        branch_name(self.number)
    }

    pub(super) fn title(&self) -> String {
        format!("Community updates for issue {}", self.number)
    }

    pub(super) fn body(&self) -> String {
        format!(
            "Updates from Rust Community for issue {}.\n\nContributor PRs whose links are \
             all in here are merged in with their own commits, so they close as merged with \
             this one.",
            self.number
        )
    }

    pub(super) fn path(&self) -> String {
        format!("draft/{}", self.file)
    }

    /// GitHub's page for opening the PR from the fork's branch, title and body filled in.
    pub(super) fn compare_url(&self, base: &str) -> String {
        let page = format!(
            "https://github.com/{}/compare/{base}...{}:{}",
            github::repo(),
            self.target.owner(),
            self.branch()
        );
        let params = [
            ("expand", "1".to_string()),
            ("title", self.title()),
            ("body", self.body()),
        ];
        url::Url::parse_with_params(&page, &params).map_or(page, String::from)
    }

    /// `md` with its community links set to this snapshot's, headings and comments kept.
    pub(super) fn apply(&self, md: &str) -> Option<String> {
        let entries: Vec<_> = self.links.iter().map(Link::entry).collect();
        twir::set_links(md, &export::lines(&entries))
    }

    /// Keys of every exported link. A contributor PR can only be merged in if all its links are
    /// among them; one with a denied or left-out link stays open, to be closed by hand.
    pub(super) fn exported_keys(&self) -> HashSet<&str> {
        self.links
            .iter()
            .flat_map(|l| l.keys.iter().map(String::as_str))
            .collect()
    }

    /// Exported links nobody approved yet: once the PR merges, its author approved them.
    pub fn unapproved(&self) -> impl Iterator<Item = &Link> {
        self.links.iter().filter(|l| !l.approved)
    }
}

pub const BRANCH_PREFIX: &str = "community-updates-";

fn branch_name(number: i32) -> String {
    format!("{BRANCH_PREFIX}{number}")
}

/// app_state key for the commit the section branch in `repo` was last pushed to from here.
pub fn head_key(repo: &str, branch: &str) -> String {
    key("section_pr_head", repo, branch)
}

/// app_state key for when the links of a push to a fork were read, as `taken_value`: its PR is
/// only recorded once the sync finds it.
pub fn taken_key(repo: &str, branch: &str) -> String {
    key("section_pr_taken", repo, branch)
}

/// The pushed commit and when its links were read.
pub fn taken_value(head: &str, at: DateTime<Utc>) -> String {
    format!("{head} {}", at.to_rfc3339())
}

/// The read time saved by `taken_value`, if it belongs to `head`: a failed save must not lend
/// an earlier push's time to a later one.
pub fn taken_at(saved: &str, head: &str) -> Option<DateTime<Utc>> {
    let (sha, at) = saved.split_once(' ')?;
    (sha == head).then_some(())?;
    Some(DateTime::parse_from_rfc3339(at).ok()?.with_timezone(&Utc))
}

fn key(prefix: &str, repo: &str, branch: &str) -> String {
    if repo.eq_ignore_ascii_case(github::repo()) {
        format!("{prefix}:{branch}")
    } else {
        // GitHub may spell the fork's owner differently from the login we stored.
        format!("{prefix}:{}:{branch}", repo.to_ascii_lowercase())
    }
}

/// Where the section branch goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The TWIR repo, once the GitHub App may write there; twix opens the PR.
    Upstream,
    /// The editor's fork, "owner/name", named like the TWIR repo. twix only pushes the branch;
    /// the editor opens the PR on GitHub, since the app can't write to the TWIR repo.
    Fork(String),
}

impl Target {
    /// The TWIR repo when the app allows it, else this editor's fork.
    pub fn pick(app: Option<&Diagnosis>, login: &str) -> Self {
        if app.is_some_and(|d| d.allows(&OPEN_SECTION_PR)) {
            Self::Upstream
        } else {
            Self::Fork(github::app::fork_of(login))
        }
    }

    pub fn repo(&self) -> &str {
        match self {
            Self::Upstream => github::repo(),
            Self::Fork(r) => r,
        }
    }

    pub(super) fn owner(&self) -> &str {
        self.repo().split_once('/').map_or("", |(o, _)| o)
    }
}

/// Err says why there's nothing to open a PR for.
pub async fn load(
    state: &AppState,
    conn: &mut store::Conn,
    editor_id: i32,
    target: Target,
) -> anyhow::Result<Result<Snapshot, String>> {
    let Some(draft) = store::current_draft(conn).await? else {
        return Ok(Err("There's no draft issue yet.".into()));
    };
    if let Some(e) = state.open_prs.editorial_for(&draft.source_file) {
        return Ok(Err(format!(
            "@{} has community PR #{} open on GitHub. Close or merge it first.",
            e.author, e.number
        )));
    }
    let Some(number) = draft.number else {
        return Ok(Err(format!(
            "The draft {} has no issue number yet.",
            draft.source_file
        )));
    };
    let taken_at = store::db_now(conn).await?;
    let Collected { links, known, .. } = collect(conn, draft.id, editor_id).await?;
    let mut prs: Vec<ContributorPr> = Vec::new();
    for l in store::open_pr_links(conn, editor_id).await? {
        match prs.iter_mut().find(|p| p.number == l.pr_number) {
            Some(p) => p.keys.push(l.url_key),
            None => prs.push(ContributorPr {
                number: l.pr_number,
                login: l.pr_author,
                keys: vec![l.url_key],
            }),
        }
    }
    prs.sort_by_key(|p| p.number);
    let branch = branch_name(number);
    let recorded = store::section_pr(conn, draft.id).await?;
    // Saved right after a push; the recorded TWIR repo PR covers a save that failed.
    let pushed_head = match store::app_state_get(conn, &head_key(target.repo(), &branch)).await? {
        Some(h) => Some(h),
        None if target == Target::Upstream => recorded.as_ref().map(|s| s.head_sha.clone()),
        None => None,
    };
    let open_section_pr = recorded
        .filter(|s| s.state == store::PrState::Open)
        .map(|s| s.pr_number);
    Ok(Ok(Snapshot {
        issue_id: draft.id,
        number,
        file: draft.source_file,
        links,
        known,
        target,
        open_section_pr,
        pushed_head,
        prs,
        taken_at,
    }))
}

/// What the export holds: the draft's items, then links of open contributor PRs.
pub struct Collected {
    /// In the export's order, without proposals.
    pub links: Vec<Link>,
    pub known: HashSet<String>,
    /// Links left out because someone denied them.
    pub denied: usize,
}

/// A ✗ on any copy of a link (draft item or PR) leaves it out. Each link appears once, the
/// draft item winning over PR copies; PR links already in a published issue are skipped.
pub async fn collect(
    conn: &mut store::Conn,
    issue_id: i32,
    editor_id: i32,
) -> anyhow::Result<Collected> {
    let rows = store::draft_items(conn, issue_id, editor_id).await?;
    let prs = store::open_pr_links(conn, editor_id).await?;
    let pr_keys: Vec<String> = prs.iter().map(|p| p.url_key.clone()).collect();
    let published = store::published_keys(conn, &pr_keys).await?;
    let keys = |r: &store::DraftItem| -> Vec<String> {
        let mut k = vec![r.url_key.clone()];
        k.extend(r.source_key.clone().filter(|s| *s != r.url_key));
        k
    };
    let prs: Vec<_> = prs
        .into_iter()
        .filter(|p| !published.contains(&p.url_key))
        .collect();
    let denied_keys: HashSet<String> = rows
        .iter()
        .filter(|r| r.denied_by.is_some())
        .flat_map(keys)
        .chain(
            prs.iter()
                .filter(|p| p.denied_by.is_some())
                .map(|p| p.url_key.clone()),
        )
        .collect();
    let mut known: HashSet<String> = rows.iter().flat_map(keys).collect();
    known.extend(prs.iter().map(|p| p.url_key.clone()));
    let mut seen = HashSet::new();
    let mut denied = HashSet::new();
    let mut links = Vec::new();
    for r in &rows {
        let k = keys(r);
        if let Some(d) = k.iter().find(|k| denied_keys.contains(*k)) {
            denied.insert(d.clone());
        } else if !k.iter().any(|k| seen.contains(k)) {
            seen.extend(k.iter().cloned());
            links.push(Link {
                source: Source::Item(r.id),
                keys: k,
                category: r.category.clone(),
                tags: r.tags.clone(),
                title: r.title.clone(),
                url: r.url.clone(),
                approved: r.accepted_by.is_some(),
            });
        }
    }
    for p in &prs {
        if denied_keys.contains(&p.url_key) {
            denied.insert(p.url_key.clone());
        } else if seen.insert(p.url_key.clone()) {
            links.push(Link {
                source: Source::PrLink(p.id),
                keys: vec![p.url_key.clone()],
                category: p.category.clone(),
                tags: p.tags.clone(),
                title: p.title.clone(),
                url: p.url.clone(),
                approved: p.accepted_by.is_some(),
            });
        }
    }
    Ok(Collected {
        links,
        known,
        denied: denied.len(),
    })
}
