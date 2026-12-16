//! Opens or updates the PR that sets the draft's community section to the export, as the
//! editor. `open` only talks to GitHub, never the DB, so tests run it against a mock.
//!
//! The branch is rebuilt from the default branch every time: one commit per contributor link,
//! with its original author, then one commit by the editor with the final section. Until the
//! GitHub App may write to the TWIR repo, the branch goes to the editor's fork instead and the
//! editor opens the PR on GitHub.

use std::collections::HashSet;

use askama::Template;
use axum::{
    Form,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use axum_extra::extract::PrivateCookieJar;
use base64::Engine as _;
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    AppError, AppState, auth,
    auth::CanEdit,
    db, export,
    github::{self, Auth},
    github_app::{self, Diagnosis, OPEN_SECTION_PR},
    github_write::{Claim, Done},
    links, page, store, twir,
};

// ---------- what the database knows ----------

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
    /// The first contributor PR that proposed it, if any.
    pub proposal: Option<store::Proposal>,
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
}

impl Snapshot {
    pub fn branch(&self) -> String {
        branch_name(self.number)
    }

    fn title(&self) -> String {
        format!("Community updates for issue {}", self.number)
    }

    fn body(&self) -> String {
        format!(
            "Updates from Rust Community for issue {}.\n\nLinks that came in through pull \
             requests keep their contributors' original commits.",
            self.number
        )
    }

    fn path(&self) -> String {
        format!("draft/{}", self.file)
    }

    /// GitHub's page for opening the PR from the fork's branch, title and body filled in.
    fn compare_url(&self, base: &str) -> String {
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
    fn apply(&self, md: &str) -> Option<String> {
        let entries: Vec<_> = self.links.iter().map(Link::entry).collect();
        twir::set_links(md, &export::lines(&entries))
    }

    /// Exported links nobody approved yet: opening the PR approves them as the editor.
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
    if repo.eq_ignore_ascii_case(github::repo()) {
        format!("section_pr_head:{branch}")
    } else {
        // GitHub may spell the fork's owner differently from the login we stored.
        format!("section_pr_head:{}:{branch}", repo.to_ascii_lowercase())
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
            Self::Fork(github_app::fork_of(login))
        }
    }

    pub fn repo(&self) -> &str {
        match self {
            Self::Upstream => github::repo(),
            Self::Fork(r) => r,
        }
    }

    fn owner(&self) -> &str {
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
    let Collected {
        mut links, known, ..
    } = collect(conn, draft.id, editor_id).await?;
    let all_keys: Vec<String> = links.iter().flat_map(|l| l.keys.clone()).collect();
    let proposals = store::first_proposals(conn, &all_keys).await?;
    for l in &mut links {
        l.proposal = l
            .keys
            .iter()
            .filter_map(|k| proposals.get(k))
            .min_by_key(|p| (p.at, p.pr_number))
            .cloned();
    }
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
                proposal: None,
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
                proposal: None,
            });
        }
    }
    Ok(Collected {
        links,
        known,
        denied: denied.len(),
    })
}

// ---------- the plan ----------

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Author {
    pub name: String,
    pub email: String,
    /// As GitHub reports it, e.g. "2026-12-10T08:00:00Z".
    pub date: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewCommit {
    /// The contributor's original author; None for the editor's own commit.
    pub author: Option<Author>,
    pub message: String,
    /// The whole draft file after this commit.
    pub content: String,
    /// The title of the link it adds; None for the editor's commit.
    pub adds: Option<String>,
}

/// Contributor links the default branch lacks, in order of first submission, and the final file.
fn plan<'a>(base: &str, snap: &'a Snapshot) -> Result<(Vec<&'a Link>, String), Refused> {
    let lines: Vec<&str> = base.split_inclusive('\n').collect();
    if twir::community_section(&lines).is_none() {
        return Err(Refused::NoSection);
    }
    let mut in_file = HashSet::new();
    let mut unknown = Vec::new();
    for item in twir::parse(base).items {
        match links::parse(&item.url) {
            Some(l) if snap.known.contains(&l.key) => {
                in_file.insert(l.key);
            }
            _ => unknown.push(item.url),
        }
    }
    if !unknown.is_empty() {
        return Err(Refused::UnknownLinks(unknown));
    }
    let final_content = snap.apply(base).ok_or(Refused::NoSection)?;
    let mut replay: Vec<&Link> = snap
        .links
        .iter()
        .filter(|l| l.proposal.is_some() && !l.keys.iter().any(|k| in_file.contains(k)))
        .collect();
    replay.sort_by_key(|l| l.proposal.as_ref().map(|p| (p.at, p.pr_number)));
    Ok((replay, final_content))
}

fn mentions_twix(s: &str) -> bool {
    s.to_lowercase().contains("twix")
}

// ---------- GitHub ----------

/// POSTs a git object as the editor; its sha.
async fn create(
    http: &reqwest::Client,
    url: &str,
    token: &str,
    body: &Value,
) -> Result<String, String> {
    let v: Value = github::write_json(http, Method::POST, url, token, body).await?;
    v.get("sha")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "GitHub's answer has no sha".to_string())
}

/// What `open` would write, from GitHub reads only.
#[derive(Debug)]
pub struct Prepared {
    pub default_branch: String,
    base_sha: String,
    base_tree: String,
    /// The draft file on the default branch.
    pub base: String,
    pub final_content: String,
    pub commits: Vec<NewCommit>,
    pub branch_exists: bool,
    pub open_pr: Option<github::Pr>,
}

impl Prepared {
    /// Changes whenever what would be written does, so a run can refuse to write anything
    /// other than what the editor previewed.
    pub fn fingerprint(&self, snap: &Snapshot) -> u64 {
        let mut text = format!(
            "{}\0{}\0{}\0{}",
            snap.issue_id,
            snap.target.repo(),
            self.base,
            self.final_content
        );
        for c in &self.commits {
            if let Some(a) = &c.author {
                text.push_str(&format!("\0{}\0{}\0{}", a.name, a.email, a.date));
            }
            text.push_str(&format!("\0{}\0{}", c.message, c.content));
        }
        for l in snap.unapproved() {
            text.push_str(&format!("\0{:?}", l.source));
        }
        crate::assets::fnv1a(text.as_bytes())
    }
}

/// Reads the default branch's draft file and the commits to replay, and builds the commits.
pub async fn prepare(
    http: &reqwest::Client,
    api: &str,
    auth: Auth<'_>,
    snap: &Snapshot,
    default_branch: &str,
) -> Result<Prepared, Refused> {
    #[derive(Deserialize)]
    struct Branch {
        commit: BranchCommit,
    }
    #[derive(Deserialize)]
    struct BranchCommit {
        sha: String,
        commit: Inner,
    }
    #[derive(Deserialize)]
    struct Inner {
        tree: Sha,
    }
    #[derive(Deserialize)]
    struct Sha {
        sha: String,
    }
    #[derive(Deserialize)]
    struct Contents {
        content: String,
    }
    #[derive(Deserialize)]
    struct Commit {
        commit: CommitData,
    }
    #[derive(Deserialize)]
    struct CommitData {
        author: Author,
        message: String,
    }
    #[derive(Deserialize)]
    struct User {
        id: i64,
    }

    let repo = format!("{api}/repos/{}", github::repo());
    let lookup = Refused::Lookup;
    let branch: Branch =
        github::get_optional(http, &format!("{repo}/branches/{default_branch}"), auth)
            .await
            .and_then(github::found)
            .map_err(lookup)?;
    let head = branch.commit.sha;
    let contents: Contents = github::get_optional(
        http,
        &format!("{repo}/contents/{}?ref={head}", snap.path()),
        auth,
    )
    .await
    .map_err(lookup)?
    .ok_or_else(|| Refused::Lookup(format!("{} isn't on {default_branch}", snap.path())))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(contents.content.replace(['\n', '\r'], ""))
        .map_err(|e| Refused::Lookup(format!("{}: {e}", snap.path())))?;
    let base = String::from_utf8(bytes)
        .map_err(|_| Refused::Lookup(format!("{} isn't UTF-8", snap.path())))?;

    let (replay, final_content) = plan(&base, snap)?;
    let mut commits = Vec::new();
    let mut co_authors: Vec<String> = Vec::new();
    let mut content = base.clone();
    for link in replay {
        let Some(p) = &link.proposal else { continue };
        let original = match &p.commit_oid {
            Some(oid) => {
                github::get_optional::<Commit>(http, &format!("{repo}/commits/{oid}"), auth)
                    .await
                    .map_err(lookup)?
                    .filter(|c| !mentions_twix(&c.commit.message))
            }
            None => None,
        };
        match original {
            Some(c) => {
                let line = export::line(&link.entry());
                content =
                    twir::insert_link(&content, &link.category, &line).ok_or(Refused::NoSection)?;
                commits.push(NewCommit {
                    author: Some(c.commit.author),
                    message: c.commit.message,
                    content: content.clone(),
                    adds: Some(link.title.clone()),
                });
            }
            // Unknown commit: credit the contributor in the editor's commit instead.
            None if p.login != "ghost" => {
                let url = format!("{api}/users/{}", p.login);
                if let Some(user) = github::get_optional::<User>(http, &url, Auth::Public)
                    .await
                    .map_err(lookup)?
                {
                    let trailer = format!(
                        "Co-authored-by: {0} <{1}+{0}@users.noreply.github.com>",
                        p.login, user.id
                    );
                    if !co_authors.contains(&trailer) {
                        co_authors.push(trailer);
                    }
                }
            }
            None => {}
        }
    }
    if content != final_content || !co_authors.is_empty() {
        let mut message = snap.title();
        if !co_authors.is_empty() {
            message.push_str("\n\n");
            message.push_str(&co_authors.join("\n"));
        }
        commits.push(NewCommit {
            author: None,
            message,
            content: final_content.clone(),
            adds: None,
        });
    }
    if commits.is_empty() {
        return Err(Refused::NothingToDo);
    }

    let branch_name = snap.branch();
    let target = format!("{api}/repos/{}", snap.target.repo());
    let existing =
        github::get_optional::<Value>(http, &format!("{target}/git/ref/heads/{branch_name}"), auth)
            .await
            .map_err(lookup)?;
    let branch_exists = existing.is_some();
    // Never force over commits someone else pushed to the branch (or a same-named branch).
    if let Some(r) = existing {
        let head = r["object"]["sha"].as_str();
        if head.is_none() || head != snap.pushed_head.as_deref() {
            return Err(Refused::BranchTaken(branch_name));
        }
    }
    let open: Vec<github::Pr> = github::get_optional(
        http,
        &format!(
            "{repo}/pulls?head={}:{branch_name}&state=open",
            snap.target.owner()
        ),
        auth,
    )
    .await
    .and_then(github::found)
    .map_err(lookup)?;
    // Anyone can open a PR from a fork's branch; only the fork owner's counts. A branch in the
    // TWIR repo needs push access to create, so any PR from it is ours.
    let (mine, others): (Vec<_>, Vec<_>) = open.into_iter().partition(|p| match &snap.target {
        Target::Upstream => true,
        Target::Fork(_) => p
            .user
            .as_ref()
            .is_some_and(|u| u.login.eq_ignore_ascii_case(snap.target.owner())),
    });
    let open_pr = mine.into_iter().next();
    if open_pr.is_none()
        && let Some(p) = others.first()
    {
        return Err(Refused::ForeignPr(p.number));
    }
    // One section PR at a time, e.g. not a new one upstream while a fork's is still open.
    if let Some(n) = snap.open_section_pr
        && open_pr.as_ref().map(|p| p.number) != Some(n)
    {
        return Err(Refused::OtherPrOpen(n));
    }
    Ok(Prepared {
        default_branch: default_branch.to_string(),
        base_sha: head,
        base_tree: branch.commit.commit.tree.sha,
        base,
        final_content,
        commits,
        branch_exists,
        open_pr,
    })
}

#[derive(Debug, PartialEq)]
pub struct Opened {
    /// None when the branch went to a fork with no PR yet: `url` is then GitHub's page for
    /// opening it.
    pub number: Option<i32>,
    pub url: String,
    pub head_sha: String,
    pub new_pr: bool,
    pub new_branch: bool,
    pub commits: usize,
}

/// Why nothing (or, for `PrFailed`, only the branch) was written.
#[derive(Debug, PartialEq)]
pub enum Refused {
    /// The GitHub App lacks contents or pull request write access.
    NoApp,
    /// The editor's own GitHub account can't push to the repo.
    NoAccess,
    /// The editor's fork can't take the branch, and why.
    NoFork {
        fork: String,
        missing: Vec<String>,
    },
    /// Someone other than the fork's owner opened a PR from its branch.
    ForeignPr(i32),
    /// Another section PR for this issue is still open.
    OtherPrOpen(i32),
    Lookup(String),
    NoSection,
    /// Links in the file's section that twix has no item for.
    UnknownLinks(Vec<String>),
    NothingToDo,
    /// The branch exists with commits not pushed from here.
    BranchTaken(String),
    /// What would be written differs from the preview.
    Changed,
    /// It would touch the default branch or mention twix.
    Unsafe(&'static str),
    /// A write failed before the branch moved: GitHub shows no change.
    Failed(String),
    /// The branch moved to `head`, but the PR couldn't be opened.
    PrFailed {
        error: String,
        head: String,
    },
}

/// Checks the app, the editor's push access and that nothing changed since the preview
/// (`expected`). Then writes the commits, moves the section branch to them and opens the PR if
/// none is open (in the TWIR repo only). The section branch is the only ref it ever writes.
pub async fn open(
    http: &reqwest::Client,
    api: &str,
    token: &str,
    app: Option<&Diagnosis>,
    snap: &Snapshot,
    expected: u64,
) -> Result<Opened, Refused> {
    let (info, reads) = match &snap.target {
        Target::Upstream => {
            if !app.is_some_and(|d| d.allows(&OPEN_SECTION_PR)) {
                return Err(Refused::NoApp);
            }
            let auth = Auth::User(token);
            let info = github::repo_info(http, api, auth)
                .await
                .map_err(Refused::Lookup)?;
            if !info.push {
                return Err(Refused::NoAccess);
            }
            (info, auth)
        }
        Target::Fork(fork) => {
            let (mine, missing) = github_app::fork_missing(http, api, token, fork)
                .await
                .map_err(|e| Refused::Lookup(e.to_string()))?;
            let Some(mine) = mine.filter(|_| missing.is_empty()) else {
                return Err(Refused::NoFork {
                    fork: fork.clone(),
                    missing,
                });
            };
            if snap.branch() == mine.default_branch {
                return Err(Refused::Unsafe(
                    "the section branch is the fork's default branch",
                ));
            }
            // The editor's token reaches only the fork; the TWIR repo is public.
            let info = github::repo_info(http, api, Auth::Public)
                .await
                .map_err(Refused::Lookup)?;
            (info, Auth::Public)
        }
    };
    let branch = snap.branch();
    if branch == info.default_branch {
        return Err(Refused::Unsafe("the section branch is the default branch"));
    }
    let p = prepare(http, api, reads, snap, &info.default_branch).await?;
    if p.fingerprint(snap) != expected {
        return Err(Refused::Changed);
    }
    let texts = [branch.as_str(), &snap.title(), &snap.body()];
    if texts
        .into_iter()
        .chain(p.commits.iter().map(|c| c.message.as_str()))
        .any(mentions_twix)
    {
        return Err(Refused::Unsafe(
            "a commit message or the PR would mention twix",
        ));
    }

    let repo = format!("{api}/repos/{}", snap.target.repo());
    let failed = Refused::Failed;
    let (mut parent, mut tree) = (p.base_sha.clone(), p.base_tree.clone());
    for c in &p.commits {
        let body = json!({
            "base_tree": tree,
            "tree": [{ "path": snap.path(), "mode": "100644", "type": "blob", "content": c.content }],
        });
        tree = create(http, &format!("{repo}/git/trees"), token, &body)
            .await
            .map_err(failed)?;
        let mut body = json!({ "message": c.message, "tree": tree, "parents": [parent] });
        if let Some(a) = &c.author {
            body["author"] = json!({ "name": a.name, "email": a.email, "date": a.date });
        }
        parent = create(http, &format!("{repo}/git/commits"), token, &body)
            .await
            .map_err(failed)?;
    }

    let (method, url, body) = if p.branch_exists {
        let url = format!("{repo}/git/refs/heads/{branch}");
        (Method::PATCH, url, json!({ "sha": parent, "force": true }))
    } else {
        let body = json!({ "ref": format!("refs/heads/{branch}"), "sha": parent });
        (Method::POST, format!("{repo}/git/refs"), body)
    };
    github::write_json::<Value>(http, method, &url, token, &body)
        .await
        .map_err(failed)?;

    let (pr, new_pr) = match (p.open_pr, &snap.target) {
        (Some(pr), _) => (pr, false),
        // Opening it needs the app on the TWIR repo: the editor does it on GitHub.
        (None, Target::Fork(_)) => {
            return Ok(Opened {
                number: None,
                url: snap.compare_url(&p.default_branch),
                head_sha: parent,
                new_pr: false,
                new_branch: !p.branch_exists,
                commits: p.commits.len(),
            });
        }
        (None, Target::Upstream) => {
            let body = json!({
                "title": snap.title(),
                "head": branch,
                "base": p.default_branch,
                "body": snap.body(),
            });
            let created: Value =
                github::write_json(http, Method::POST, &format!("{repo}/pulls"), token, &body)
                    .await
                    .map_err(|error| Refused::PrFailed {
                        error,
                        head: parent.clone(),
                    })?;
            let pr: github::Pr =
                serde_json::from_value(created).map_err(|e| Refused::PrFailed {
                    error: e.to_string(),
                    head: parent.clone(),
                })?;
            (pr, true)
        }
    };
    Ok(Opened {
        number: Some(pr.number),
        url: pr.html_url,
        head_sha: parent,
        new_pr,
        new_branch: !p.branch_exists,
        commits: p.commits.len(),
    })
}

// ---------- pages ----------

// A guard: the target is picked from the same app check, so this means it changed meanwhile.
const NO_APP: &str = "The twix GitHub App can no longer write contents and pull requests on the \
                      repo. Preview the section PR again; the home page shows what's missing.";

const NOTHING: &str = "Nothing was written to GitHub.";

impl Refused {
    /// Why, for the preview; `outcome` adds what it means for GitHub after a run.
    fn reason(&self, number: i32) -> String {
        match self {
            Self::NoApp => NO_APP.into(),
            Self::NoAccess => format!(
                "Your GitHub account can't push to {} (that takes write access).",
                github::repo()
            ),
            Self::NoFork { fork, missing } => format!(
                "Until the twix GitHub App is installed on {0}, the section PR goes through your \
                 fork {fork}, which isn't ready: {1}. Fork {0} under your account (keep the \
                 name) and install the app on just that fork with contents: write, then press \
                 Check now on the home page.",
                github::repo(),
                missing.join(", ")
            ),
            Self::ForeignPr(n) => format!(
                "PR #{n} from your fork's branch was opened by someone else. Close it on GitHub, \
                 then try again."
            ),
            Self::OtherPrOpen(n) => format!(
                "Section PR #{n} is still open. Close it on GitHub first, or update it from \
                 where it was opened."
            ),
            Self::Lookup(e) => format!("Couldn't read from GitHub ({e})."),
            Self::NoSection => format!(
                "The draft file for issue {number} has no “Updates from Rust Community” section."
            ),
            Self::UnknownLinks(urls) => format!(
                "The draft file has links twix doesn't know: {}. Run an import first (Admin \
                 page), then try again.",
                urls.join(", ")
            ),
            Self::NothingToDo => "The draft file already matches the export.".into(),
            Self::BranchTaken(b) => format!(
                "The branch {b} already exists with commits that weren't pushed from here, \
                 e.g. a fix someone added to the PR. Merge or move those changes, or delete \
                 the branch, then try again."
            ),
            Self::Changed => "The draft changed since you previewed it. Have another look and \
                              try again."
                .into(),
            Self::Unsafe(why) => format!("Refused: {why}."),
            Self::Failed(e) => format!(
                "Writing to GitHub failed ({e}) before the branch moved, so GitHub shows no \
                 change. Try again."
            ),
            Self::PrFailed { error: e, .. } => format!(
                "The branch is updated, but opening the PR failed ({e}). Try again: the branch \
                 is rebuilt each time."
            ),
        }
    }

    fn outcome(&self, number: i32) -> String {
        match self {
            Self::Failed(_) | Self::PrFailed { .. } => self.reason(number),
            _ => format!("{} {NOTHING}", self.reason(number)),
        }
    }
}

struct DiffLine {
    /// '+', '-', ' ', or '…' for skipped unchanged lines.
    sign: char,
    text: String,
}

/// Line diff of a and b, by longest common subsequence.
fn diff(a: &[&str], b: &[&str]) -> Vec<DiffLine> {
    let (n, m) = (a.len(), b.len());
    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let line = |sign, text: &str| DiffLine {
        sign,
        text: text.trim_end_matches(['\n', '\r']).to_string(),
    };
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < n && j < m {
        if a[i] == b[j] {
            out.push(line(' ', a[i]));
            (i, j) = (i + 1, j + 1);
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            out.push(line('-', a[i]));
            i += 1;
        } else {
            out.push(line('+', b[j]));
            j += 1;
        }
    }
    out.extend(a[i..].iter().map(|l| line('-', l)));
    out.extend(b[j..].iter().map(|l| line('+', l)));
    out
}

/// Lines of unchanged context kept around each change.
const CONTEXT: usize = 3;

/// Keeps `CONTEXT` lines around changes; longer unchanged runs become one '…' line.
fn around_changes(lines: Vec<DiffLine>) -> Vec<DiffLine> {
    let near = |i: usize| {
        let lo = i.saturating_sub(CONTEXT);
        let hi = (i + CONTEXT + 1).min(lines.len());
        lines[lo..hi].iter().any(|l| l.sign != ' ')
    };
    let keep: Vec<bool> = (0..lines.len()).map(near).collect();
    let mut out = Vec::new();
    let mut skipped = 0;
    for (l, keep) in lines.into_iter().zip(keep) {
        if keep {
            if skipped > 0 {
                out.push(gap(skipped));
                skipped = 0;
            }
            out.push(l);
        } else {
            skipped += 1;
        }
    }
    if skipped > 0 {
        out.push(gap(skipped));
    }
    out
}

fn gap(n: usize) -> DiffLine {
    DiffLine {
        sign: '…',
        text: format!("{n} unchanged line{}", if n == 1 { "" } else { "s" }),
    }
}

/// The community section's lines of a file.
fn section_lines(md: &str) -> Vec<&str> {
    let lines: Vec<&str> = md.split_inclusive('\n').collect();
    match twir::community_section(&lines) {
        Some(s) => lines[s.heading..s.end].to_vec(),
        None => Vec::new(),
    }
}

struct CommitView {
    /// "Name <email>", or None for the editor's own commit.
    author: Option<String>,
    date: String,
    message: String,
    adds: Option<String>,
}

struct Preview {
    /// The editor's fork the branch goes to, when not the TWIR repo.
    fork: Option<String>,
    fingerprint: String,
    branch: String,
    branch_exists: bool,
    default_branch: String,
    open_pr: Option<github::Pr>,
    diff: Vec<DiffLine>,
    commits: Vec<CommitView>,
    approve: Vec<Link>,
}

impl Preview {
    /// Lines with this sign in the diff, for the collapsed heading.
    fn lines(&self, sign: char) -> usize {
        self.diff.iter().filter(|l| l.sign == sign).count()
    }
}

#[derive(Template)]
#[template(path = "section_pr.html")]
struct PreviewPage {
    me: db::User,
    number: Option<i32>,
    recorded: Option<store::SectionPr>,
    blocked: Option<String>,
    preview: Option<Preview>,
}

/// What the last saved look at the editor's fork found missing, before anything is fetched.
fn stored_fork_missing(stored: Option<github_app::ForkCheck>, fork: &str) -> Vec<String> {
    match stored {
        Some(f) if f.fork.eq_ignore_ascii_case(fork) => f.missing,
        _ => vec!["not checked yet".into()],
    }
}

pub async fn preview(
    State(state): State<AppState>,
    CanEdit(me): CanEdit,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let mut p = PreviewPage {
        me,
        number: None,
        recorded: None,
        blocked: None,
        preview: None,
    };
    let app = github_app::load(&mut conn).await?;
    let target = Target::pick(app.as_ref(), &p.me.github_login);
    let snap = match load(&state, &mut conn, p.me.id, target).await? {
        Ok(s) => s,
        Err(why) => {
            p.blocked = Some(why);
            return Ok(page(p));
        }
    };
    p.number = Some(snap.number);
    p.recorded = store::section_pr(&mut conn, snap.issue_id).await?;
    if let Target::Fork(fork) = &snap.target {
        let stored = github_app::load_fork(&mut conn, &p.me.github_login).await?;
        let missing = stored_fork_missing(stored, fork);
        if !missing.is_empty() {
            let r = Refused::NoFork {
                fork: fork.clone(),
                missing,
            };
            p.blocked = Some(r.reason(snap.number));
            return Ok(page(p));
        }
    }
    drop(conn);

    // Read-only, so the server token will do; the editor's token comes after confirming.
    let prepared = match github::repo_info(&state.http, github::API, Auth::Public).await {
        Ok(info) => {
            prepare(
                &state.http,
                github::API,
                Auth::Public,
                &snap,
                &info.default_branch,
            )
            .await
        }
        Err(e) => Err(Refused::Lookup(e)),
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(r) => {
            p.blocked = Some(r.reason(snap.number));
            return Ok(page(p));
        }
    };
    p.preview = Some(Preview {
        fork: match &snap.target {
            Target::Fork(f) => Some(f.clone()),
            Target::Upstream => None,
        },
        fingerprint: format!("{:016x}", prepared.fingerprint(&snap)),
        branch: snap.branch(),
        branch_exists: prepared.branch_exists,
        default_branch: prepared.default_branch.clone(),
        diff: around_changes(diff(
            &section_lines(&prepared.base),
            &section_lines(&prepared.final_content),
        )),
        commits: prepared
            .commits
            .iter()
            .map(|c| CommitView {
                author: c
                    .author
                    .as_ref()
                    .map(|a| format!("{} <{}>", a.name, a.email)),
                date: c.author.as_ref().map_or_default(|a| a.date.clone()),
                message: c.message.clone(),
                adds: c.adds.clone(),
            })
            .collect(),
        approve: snap.unapproved().cloned().collect(),
        open_pr: prepared.open_pr,
    });
    Ok(page(p))
}

/// What the editor confirmed, carried through the GitHub sign-in in the encrypted purpose
/// cookie: "section-pr:{issue id}:{fingerprint}".
#[derive(Debug, PartialEq)]
pub struct Pending {
    pub issue_id: i32,
    pub fingerprint: u64,
}

impl Pending {
    pub fn purpose(&self) -> String {
        format!(
            "{}{}:{:016x}",
            auth::PURPOSE_SECTION_PR,
            self.issue_id,
            self.fingerprint
        )
    }

    pub fn parse(purpose: &str) -> Option<Self> {
        let (issue, fp) = purpose
            .strip_prefix(auth::PURPOSE_SECTION_PR)?
            .split_once(':')?;
        Some(Self {
            issue_id: issue.parse().ok().filter(|n| *n > 0)?,
            fingerprint: parse_fingerprint(fp)?,
        })
    }
}

fn parse_fingerprint(s: &str) -> Option<u64> {
    (s.len() == 16)
        .then(|| u64::from_str_radix(s, 16).ok())
        .flatten()
}

#[derive(Deserialize)]
pub struct StartForm {
    fingerprint: String,
}

/// `link` is a URL and its label.
fn done(
    me: &db::User,
    tone: &'static str,
    message: String,
    link: Option<(String, &str)>,
) -> Response {
    page(Done {
        me: me.clone(),
        heading: "Section PR".into(),
        tone,
        message,
        links: link
            .map(|(url, label)| (url, label.to_string()))
            .into_iter()
            .collect(),
        back: "/community",
    })
}

/// Sends the editor through a fresh GitHub sign-in; `finish` runs when they come back.
pub async fn start(
    State(state): State<AppState>,
    CanEdit(me): CanEdit,
    jar: PrivateCookieJar,
    Form(form): Form<StartForm>,
) -> Result<Response, AppError> {
    if state.config.dev_login.is_some() {
        let msg = format!(
            "Dev login has no GitHub token, so the section PR can't be opened from here. {NOTHING}"
        );
        return Ok((StatusCode::BAD_REQUEST, done(&me, "warn", msg, None)).into_response());
    }
    let Some(fingerprint) = parse_fingerprint(&form.fingerprint) else {
        return Ok((StatusCode::BAD_REQUEST, "Reload the page and try again.").into_response());
    };
    let mut conn = state.pool.get().await?;
    let Some(draft) = store::current_draft(&mut conn).await? else {
        let msg = format!("There's no draft issue anymore. {NOTHING}");
        return Ok((StatusCode::CONFLICT, done(&me, "warn", msg, None)).into_response());
    };
    let pending = Pending {
        issue_id: draft.id,
        fingerprint,
    };
    tracing::info!(by = %me.github_login, issue = ?draft.number, "section PR requested");
    auth::authorize(&state, jar, Some(&pending.purpose()))
}

/// Runs from the sign-in callback with the editor's fresh token.
pub async fn finish(
    state: &AppState,
    editor: &db::User,
    token: &str,
    pending: Pending,
) -> Result<Response, AppError> {
    if !editor.can_edit() {
        return Ok((StatusCode::FORBIDDEN, "Readers can't change anything.").into_response());
    }
    let Some(claim) = Claim::take("section-pr".into()) else {
        let msg = "A section PR is already being written. Nothing more was written.";
        return Ok(done(editor, "warn", msg.into(), None));
    };
    let mut conn = state.pool.get().await?;
    let app = github_app::load(&mut conn).await?;
    let target = Target::pick(app.as_ref(), &editor.github_login);
    let snap = match load(state, &mut conn, editor.id, target).await? {
        Ok(s) if s.issue_id == pending.issue_id => s,
        Ok(_) => {
            let msg = format!("The draft issue changed since your preview. {NOTHING}");
            return Ok(done(editor, "warn", msg, None));
        }
        Err(why) => {
            return Ok(done(editor, "warn", format!("{why} {NOTHING}"), None));
        }
    };
    drop(conn);

    let http = github::write_client()?;
    // Detached, so a client disconnect can't drop it between writing and recording.
    let task = tokio::spawn({
        let (state, token, snap) = (state.clone(), token.to_string(), snap.clone());
        let (login, editor_id) = (editor.github_login.clone(), editor.id);
        async move {
            let _claim = claim;
            let result = open(
                &http,
                github::API,
                &token,
                app.as_ref(),
                &snap,
                pending.fingerprint,
            )
            .await;
            let recorded = record(&state, &snap, editor_id, &login, &result).await;
            (result, recorded)
        }
    });
    let (result, recorded) = task.await?;
    let (tone, message, link) = match result {
        Ok(o) => {
            let (tone, message) = opened_message(&o, &snap.target, recorded);
            let label = if o.number.is_some() {
                "The PR on GitHub"
            } else {
                "Open the PR on GitHub"
            };
            (tone, message, Some((o.url, label)))
        }
        Err(r) => ("error", r.outcome(snap.number), None),
    };
    Ok(done(editor, tone, message, link))
}

/// Saves the pushed head, then records the PR. Returns how many links it approved.
async fn record(
    state: &AppState,
    snap: &Snapshot,
    editor_id: i32,
    login: &str,
    result: &Result<Opened, Refused>,
) -> Option<usize> {
    // Before anything else can fail, so a retry may force-update the branch again.
    let pushed = match result {
        Ok(o) => Some(o.head_sha.as_str()),
        Err(Refused::PrFailed { head, .. }) => Some(head.as_str()),
        Err(_) => None,
    };
    if let Some(head) = pushed {
        let saved = async {
            let mut conn = state.pool.get().await?;
            let key = head_key(snap.target.repo(), &snap.branch());
            store::app_state_set(&mut conn, &key, head).await
        }
        .await;
        if let Err(e) = saved {
            tracing::error!(error = ?e, %head, "section branch head not saved");
        }
    }
    // Keep the home page and the preview in step with what this run found about the fork.
    if let Target::Fork(fork) = &snap.target {
        let missing = match result {
            Ok(_) => Some(Vec::new()),
            Err(Refused::NoFork { missing, .. }) => Some(missing.clone()),
            Err(_) => None,
        };
        if let Some(missing) = missing {
            let saved = async {
                let mut conn = state.pool.get().await?;
                github_app::save_fork(&mut conn, login, fork, missing).await
            }
            .await;
            if let Err(e) = saved {
                tracing::warn!(error = ?e, %fork, "fork check not saved");
            }
        }
    }
    let o = match result {
        Ok(o) => o,
        Err(r) => {
            tracing::warn!(by = %login, refused = ?r, "section PR not written");
            return None;
        }
    };
    tracing::info!(by = %login, pr = ?o.number, repo = snap.target.repo(), commits = o.commits, "section PR written");
    let (mut items, mut pr_links) = (Vec::new(), Vec::new());
    for l in snap.unapproved() {
        match l.source {
            Source::Item(id) => items.push(id),
            Source::PrLink(id) => pr_links.push(id),
        }
    }
    let recorded = async {
        let mut conn = state.pool.get().await?;
        let Some(pr_number) = o.number else {
            // No PR yet: the open-PR sync records it once the editor opened it on GitHub.
            return store::approve_links(&mut conn, editor_id, &items, &pr_links).await;
        };
        let new = store::NewSectionPr {
            issue_id: snap.issue_id,
            pr_number,
            branch: &snap.branch(),
            editor_id,
            head_sha: &o.head_sha,
        };
        store::record_section_pr(&mut conn, &new, &items, &pr_links).await
    }
    .await;
    if let Err(e) = &recorded {
        tracing::error!(error = ?e, pr = ?o.number, "section PR written but not recorded");
    }
    recorded.ok()
}

/// Tone and message after GitHub accepted the PR; `recorded` is what `record` returned.
fn opened_message(o: &Opened, target: &Target, recorded: Option<usize>) -> (&'static str, String) {
    let n = o.commits;
    let commits = format!("{n} commit{}", if n == 1 { "" } else { "s" });
    let what = match o.number {
        Some(pr) if o.new_pr => format!("Opened PR #{pr} with {commits}."),
        Some(pr) => format!("Updated PR #{pr} with {commits}."),
        None => format!(
            "Pushed {commits} to {}. Open the PR on GitHub now to finish: the link below has it \
             filled in. Votes made before you open it won't be in it; preview again for those.",
            target.repo()
        ),
    };
    match recorded {
        Some(n) => (
            "ok",
            format!(
                "{what} You approved {n} link{} nobody had voted on.",
                if n == 1 { "" } else { "s" }
            ),
        ),
        None => (
            "warn",
            format!(
                "{what} Recording it here failed, so its links weren't approved and the \
                 draft page doesn't show it yet. Open the preview again to retry."
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        Json,
        http::{Method, StatusCode},
        response::{IntoResponse, Response},
    };
    use chrono::TimeZone;
    use serde_json::{Value, json};

    use super::*;
    use crate::github_mock::{self, Log, Request, not_found, writes};

    const TOKEN: &str = "user-token";
    const REPO: &str = "/repos/rust-lang/this-week-in-rust";
    const FILE: &str = "2026-12-16-this-week-in-rust.md";
    const HEAD: &str = "1111111111111111111111111111111111111111";
    const OID_ALICE: &str = "a11ce00000000000000000000000000000000000";
    const OID_GONE: &str = "dead000000000000000000000000000000000000";
    const BRANCH: &str = "community-updates-682";
    const FORK: &str = "/repos/ed/this-week-in-rust";

    const BASE: &str = "\
Title: This Week in Rust 682
Number: 682

## Updates from Rust Community

<!--
Each submitted link should be of the form:

* [Title of the linked Page](https://example.com/my_article)
-->

### Official

### Foundation
* [Merged earlier](https://merged.example/a)

### Observations/Thoughts
* [Denied one](https://denied.example/x)

## Crate of the Week

* [not a community link](https://crates.io/crates/foo)
";

    fn proposal(key: &str, login: &str, oid: Option<&str>, day: u32, pr: i32) -> store::Proposal {
        store::Proposal {
            url_key: key.into(),
            login: login.into(),
            commit_oid: oid.map(str::to_string),
            pr_number: pr,
            at: chrono::Utc
                .with_ymd_and_hms(2026, 12, day, 8, 0, 0)
                .unwrap(),
        }
    }

    fn link(id: i32, key: &str, cat: &str, title: &str, approved: bool) -> Link {
        Link {
            source: Source::Item(id),
            keys: vec![key.into()],
            category: cat.into(),
            tags: String::new(),
            title: title.into(),
            url: format!("https://{key}"),
            approved,
            proposal: None,
        }
    }

    /// Bob's link was proposed later than Alice's but listed first; Carol's commit is gone;
    /// Dave's row predates commit recording; the editor submitted one link directly.
    fn snapshot() -> Snapshot {
        let mut bob = link(
            2,
            "bob.example/post",
            "Observations/Thoughts",
            "Bob's post",
            true,
        );
        bob.proposal = Some(proposal(&bob.keys[0], "bob", Some("b0b"), 11, 102));
        let mut alice = link(3, "alice.example/post", "Research", "Alice's post", false);
        alice.proposal = Some(proposal(&alice.keys[0], "alice", Some(OID_ALICE), 10, 101));
        let mut carol = link(4, "carol.example/post", "Official", "Carol's post", false);
        carol.proposal = Some(proposal(&carol.keys[0], "carol", Some(OID_GONE), 12, 103));
        let mut dave = link(5, "dave.example/post", "Official", "Dave's post", true);
        dave.proposal = Some(proposal(&dave.keys[0], "dave", None, 13, 104));
        let mut merged = link(1, "merged.example/a", "Foundation", "Merged earlier", true);
        merged.proposal = Some(proposal(&merged.keys[0], "erin", Some("e"), 1, 100));
        let editor = link(
            6,
            "editor.example/new",
            "Foundation",
            "Editor's pick",
            false,
        );
        let links = vec![merged, bob, alice, carol, dave, editor];
        let mut known: HashSet<String> = links.iter().map(|l| l.keys[0].clone()).collect();
        known.insert("denied.example/x".into());
        Snapshot {
            issue_id: 7,
            number: 682,
            file: FILE.into(),
            links,
            known,
            target: Target::Upstream,
            pushed_head: Some("old".into()),
            open_section_pr: None,
        }
    }

    struct Mock {
        base: String,
        push: bool,
        default_branch: &'static str,
        branch_exists: bool,
        open_pr: Option<i32>,
        /// Answer POST /git/commits with a 500 from this call on (1-based).
        fail_commit: Option<usize>,
        pr_status: StatusCode,
        /// How ready the editor's fork is.
        fork: Fork,
        /// The fork's default branch.
        fork_default: &'static str,
        /// Who opened `open_pr`.
        pr_author: &'static str,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Fork {
        Ready,
        Missing,
        NoPush,
        NoApp,
        NotListed,
        ReadOnly,
    }

    impl Default for Mock {
        fn default() -> Self {
            Self {
                base: BASE.into(),
                push: true,
                default_branch: "main",
                branch_exists: false,
                open_pr: None,
                fail_commit: None,
                pr_status: StatusCode::CREATED,
                fork: Fork::Ready,
                fork_default: "main",
                pr_author: "ed",
            }
        }
    }

    async fn serve(mock: Mock) -> (String, Log) {
        github_mock::serve(move |r, n| respond(&mock, r, n)).await
    }

    /// The PR at the URL the tests expect.
    fn pr_json(number: i32) -> Value {
        let mut pr = github_mock::pr(number);
        pr["html_url"] = json!(format!("https://github.com/pr/{number}"));
        pr
    }

    /// GitHub as far as the section PR goes; `n` counts calls to the same method and path.
    fn respond(mock: &Mock, r: &Request, n: usize) -> Response {
        match (&r.method, r.path.as_str()) {
            (&Method::GET, FORK) if mock.fork != Fork::Missing => {
                return Json(json!({
                    "default_branch": mock.fork_default,
                    "permissions": { "push": mock.fork != Fork::NoPush },
                    "parent": { "full_name": "rust-lang/this-week-in-rust" },
                }))
                .into_response();
            }
            (&Method::GET, "/user/installations") if mock.fork == Fork::NoApp => {
                return Json(json!({ "installations": [] })).into_response();
            }
            (&Method::GET, "/user/installations") => {
                let contents = if mock.fork == Fork::ReadOnly {
                    "read"
                } else {
                    "write"
                };
                return Json(json!({ "installations": [{
                    "id": 7, "account": { "login": "ed" }, "repository_selection": "selected",
                    "permissions": { "contents": contents, "metadata": "read" },
                }]}))
                .into_response();
            }
            (&Method::GET, "/user/installations/7/repositories") => {
                let repos = if mock.fork == Fork::NotListed {
                    json!([])
                } else {
                    json!([{ "full_name": "ed/this-week-in-rust" }])
                };
                return Json(json!({ "repositories": repos })).into_response();
            }
            _ => {}
        }
        let path = r
            .path
            .strip_prefix(REPO)
            .or_else(|| r.path.strip_prefix(FORK))
            .unwrap_or(&r.path);
        match (&r.method, path) {
            (&Method::GET, "") => Json(json!({
                "default_branch": mock.default_branch,
                "permissions": { "admin": false, "push": mock.push, "pull": true },
            }))
            .into_response(),
            (&Method::GET, p) if p == format!("/branches/{}", mock.default_branch) => Json(json!({
                "commit": { "sha": HEAD, "commit": { "tree": { "sha": "tree-0" } } },
            }))
            .into_response(),
            (&Method::GET, p) if p == format!("/contents/draft/{FILE}") => {
                let content = base64::engine::general_purpose::STANDARD.encode(&mock.base);
                // GitHub wraps the base64 at 60 columns.
                let wrapped: Vec<String> = content
                    .as_bytes()
                    .chunks(60)
                    .map(|c| String::from_utf8(c.to_vec()).unwrap())
                    .collect();
                Json(json!({ "content": wrapped.join("\n"), "encoding": "base64" }))
                    .into_response()
            }
            (&Method::GET, p) if p == format!("/commits/{OID_ALICE}") => Json(json!({
                "sha": OID_ALICE,
                "commit": {
                    "author": { "name": "Alice A.", "email": "alice@example.com", "date": "2026-12-10T08:00:00Z" },
                    "message": "Add Alice's post\n\nFirst time contributing!",
                },
            }))
            .into_response(),
            (&Method::GET, "/commits/b0b") => Json(json!({
                "sha": "b0b",
                "commit": {
                    "author": { "name": "Bob", "email": "bob@example.com", "date": "2026-12-11T09:30:00+02:00" },
                    "message": "Add Bob's post",
                },
            }))
            .into_response(),
            (&Method::GET, "/users/carol") => Json(json!({ "login": "carol", "id": 303 })).into_response(),
            (&Method::GET, "/users/dave") => Json(json!({ "login": "dave", "id": 404 })).into_response(),
            (&Method::GET, p) if p == format!("/git/ref/heads/{BRANCH}") => {
                if mock.branch_exists {
                    Json(json!({ "ref": format!("refs/heads/{BRANCH}"), "object": { "sha": "old" } }))
                        .into_response()
                } else {
                    not_found()
                }
            }
            (&Method::GET, "/pulls") => Json(
                mock.open_pr.map_or_default(|n| {
                    let mut pr = pr_json(n);
                    pr["user"]["login"] = json!(mock.pr_author);
                    vec![pr]
                }),
            )
            .into_response(),
            (&Method::POST, "/git/trees") => {
                (StatusCode::CREATED, Json(json!({ "sha": format!("tree-{n}") }))).into_response()
            }
            (&Method::POST, "/git/commits") if mock.fail_commit.is_some_and(|f| n >= f) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": "boom" })),
            )
                .into_response(),
            (&Method::POST, "/git/commits") => {
                (StatusCode::CREATED, Json(json!({ "sha": format!("commit-{n}") }))).into_response()
            }
            (&Method::POST, "/git/refs") => {
                (StatusCode::CREATED, Json(json!({ "ref": "x", "object": {} }))).into_response()
            }
            (&Method::PATCH, p) if p == format!("/git/refs/heads/{BRANCH}") => {
                Json(json!({ "ref": "x", "object": {} })).into_response()
            }
            (&Method::POST, "/pulls") => (
                mock.pr_status,
                Json({
                    let mut pr = pr_json(9160);
                    pr["message"] = json!("nope");
                    pr
                }),
            )
                .into_response(),
            _ => not_found(),
        }
    }

    /// The fingerprint a preview of the same state would have shown.
    async fn previewed(api: &str, snap: &Snapshot) -> u64 {
        let http = reqwest::Client::new();
        prepare(&http, api, Auth::Public, snap, "main")
            .await
            .map_or_default(|p| p.fingerprint(snap))
    }

    fn app(contents: &str) -> Diagnosis {
        Diagnosis {
            checked_at: chrono::Utc::now(),
            checked_by: "ed".into(),
            seen_on: vec![],
            install: Some(github_app::Install {
                selection: "all".into(),
                repo_included: true,
                permissions: [
                    ("contents".into(), contents.into()),
                    ("pull_requests".into(), "write".into()),
                ]
                .into(),
            }),
        }
    }

    async fn run_with(
        mock: Mock,
        snap: &Snapshot,
        app: Diagnosis,
    ) -> (Result<Opened, Refused>, Vec<Request>) {
        let (api, log) = serve(mock).await;
        let expected = previewed(&api, snap).await;
        log.lock().unwrap().clear();
        let http = reqwest::Client::new();
        let result = open(&http, &api, TOKEN, Some(&app), snap, expected).await;
        let log = log.lock().unwrap().clone();
        for r in &log {
            // Only the user lookup for co-author trailers goes without the editor's token.
            if r.path.starts_with("/users/") {
                assert_ne!(r.auth.as_deref(), Some("Bearer user-token"), "{r:?}");
            } else {
                assert_eq!(r.auth.as_deref(), Some("Bearer user-token"), "{r:?}");
                assert!(r.path.starts_with(REPO), "unexpected request {r:?}");
            }
        }
        (result, log)
    }

    async fn run(mock: Mock) -> (Result<Opened, Refused>, Vec<Request>) {
        run_with(mock, &snapshot(), app("write")).await
    }

    fn sig(r: &Request) -> String {
        let path = r.path.strip_prefix(REPO).unwrap_or(&r.path);
        format!("{} {path}", r.method)
    }

    fn commit_bodies(log: &[Request]) -> Vec<&Value> {
        log.iter()
            .filter(|r| r.method == Method::POST && r.path.ends_with("/git/commits"))
            .filter_map(|r| r.body.as_ref())
            .collect()
    }

    #[tokio::test]
    async fn replays_contributors_then_commits_the_section_and_opens_the_pr() {
        let (result, log) = run(Mock::default()).await;
        assert_eq!(
            result,
            Ok(Opened {
                number: Some(9160),
                url: "https://github.com/pr/9160".into(),
                head_sha: "commit-3".into(),
                new_pr: true,
                new_branch: true,
                commits: 3,
            })
        );
        let sigs: Vec<String> = log.iter().map(sig).collect();
        assert_eq!(
            sigs,
            [
                "GET ".to_string(),
                "GET /branches/main".into(),
                format!("GET /contents/draft/{FILE}"),
                format!("GET /commits/{OID_ALICE}"),
                "GET /commits/b0b".into(),
                format!("GET /commits/{OID_GONE}"),
                "GET /users/carol".into(),
                "GET /users/dave".into(),
                format!("GET /git/ref/heads/{BRANCH}"),
                "GET /pulls".into(),
                "POST /git/trees".into(),
                "POST /git/commits".into(),
                "POST /git/trees".into(),
                "POST /git/commits".into(),
                "POST /git/trees".into(),
                "POST /git/commits".into(),
                "POST /git/refs".into(),
                "POST /pulls".into(),
            ]
        );
        assert_eq!(
            log[2].query.as_deref(),
            Some(format!("ref={HEAD}").as_str())
        );
        assert_eq!(
            log[9].query.as_deref(),
            Some(format!("head=rust-lang:{BRANCH}&state=open").as_str())
        );

        // Contributors first, in order of first submission, with their original commits.
        let commits = commit_bodies(&log);
        assert_eq!(
            commits[0]["author"],
            json!({ "name": "Alice A.", "email": "alice@example.com", "date": "2026-12-10T08:00:00Z" })
        );
        assert_eq!(
            commits[0]["message"],
            "Add Alice's post\n\nFirst time contributing!"
        );
        assert_eq!(commits[0]["parents"], json!([HEAD]));
        assert_eq!(
            commits[1]["author"],
            json!({ "name": "Bob", "email": "bob@example.com", "date": "2026-12-11T09:30:00+02:00" })
        );
        assert_eq!(commits[1]["message"], "Add Bob's post");
        assert_eq!(commits[1]["parents"], json!(["commit-1"]));
        // The editor's commit: no author, so it's the token's user, crediting the rest.
        assert_eq!(commits[2].get("author"), None);
        assert_eq!(commits[2].get("committer"), None);
        assert_eq!(
            commits[2]["message"],
            "Community updates for issue 682\n\n\
             Co-authored-by: carol <303+carol@users.noreply.github.com>\n\
             Co-authored-by: dave <404+dave@users.noreply.github.com>"
        );
        assert_eq!(commits[2]["parents"], json!(["commit-2"]));

        // Each tree builds on the last; the contributor commits only add their line.
        let trees: Vec<&Value> = log
            .iter()
            .filter(|r| r.path.ends_with("/git/trees"))
            .filter_map(|r| r.body.as_ref())
            .collect();
        assert_eq!(trees[0]["base_tree"], "tree-0");
        assert_eq!(trees[1]["base_tree"], "tree-1");
        let content = |i: usize| trees[i]["tree"][0]["content"].as_str().unwrap().to_string();
        assert_eq!(trees[0]["tree"][0]["path"], format!("draft/{FILE}"));
        assert_eq!(
            content(0),
            BASE.replace(
                "### Observations/Thoughts\n* [Denied one](https://denied.example/x)\n\n",
                "### Observations/Thoughts\n* [Denied one](https://denied.example/x)\n\n\
                 ### Research\n* [Alice's post](https://alice.example/post)\n\n",
            )
        );
        assert_eq!(
            content(1),
            content(0).replace(
                "* [Denied one](https://denied.example/x)\n",
                "* [Denied one](https://denied.example/x)\n* [Bob's post](https://bob.example/post)\n",
            )
        );
        let snap = snapshot();
        assert_eq!(content(2), snap.apply(BASE).unwrap());
        assert!(!content(2).contains("denied.example"));
        assert!(content(2).contains("Each submitted link should be of the form"));

        let w = writes(&log);
        assert_eq!(
            w[6].body,
            Some(json!({ "ref": format!("refs/heads/{BRANCH}"), "sha": "commit-3" }))
        );
        assert_eq!(
            w[7].body
                .as_ref()
                .map(|b| (&b["title"], &b["head"], &b["base"])),
            Some((
                &json!("Community updates for issue 682"),
                &json!(BRANCH),
                &json!("main")
            ))
        );
    }

    #[tokio::test]
    async fn an_existing_branch_is_force_updated_and_an_open_pr_reused() {
        let mock = Mock {
            branch_exists: true,
            open_pr: Some(9100),
            ..Default::default()
        };
        let (result, log) = run(mock).await;
        let opened = result.unwrap();
        assert_eq!(
            (opened.number, opened.new_pr, opened.new_branch),
            (Some(9100), false, false)
        );
        let w = writes(&log);
        let last = w.last().unwrap();
        assert_eq!(sig(last), format!("PATCH /git/refs/heads/{BRANCH}"));
        assert_eq!(last.body, Some(json!({ "sha": "commit-3", "force": true })));
        assert!(!w.iter().any(|r| r.path.ends_with("/pulls")), "{w:?}");
    }

    #[tokio::test]
    async fn an_existing_branch_without_open_pr_gets_a_new_pr() {
        let mock = Mock {
            branch_exists: true,
            ..Default::default()
        };
        let (result, log) = run(mock).await;
        assert!(result.unwrap().new_pr);
        let w = writes(&log);
        assert_eq!(
            sig(w[w.len() - 2]),
            format!("PATCH /git/refs/heads/{BRANCH}")
        );
        assert_eq!(sig(w[w.len() - 1]), "POST /pulls");
    }

    /// Whatever the run, the section branch is the only ref written and the PR merges into the
    /// default branch.
    #[tokio::test]
    async fn only_the_section_branch_is_ever_written() {
        for mock in [
            Mock::default(),
            Mock {
                branch_exists: true,
                ..Default::default()
            },
        ] {
            let (_, log) = run(mock).await;
            for r in writes(&log) {
                match sig(r).as_str() {
                    "POST /git/trees" | "POST /git/commits" => {}
                    "POST /git/refs" => assert_eq!(
                        r.body.as_ref().unwrap()["ref"],
                        format!("refs/heads/{BRANCH}")
                    ),
                    "POST /pulls" => assert_eq!(r.body.as_ref().unwrap()["head"], BRANCH),
                    s => assert_eq!(s, format!("PATCH /git/refs/heads/{BRANCH}")),
                }
            }
        }
        // A default branch named like the section branch is refused before anything is written.
        let mock = Mock {
            default_branch: BRANCH,
            ..Default::default()
        };
        let (api, log) = serve(mock).await;
        let http = reqwest::Client::new();
        let result = open(&http, &api, TOKEN, Some(&app("write")), &snapshot(), 0).await;
        assert!(matches!(result, Err(Refused::Unsafe(_))), "{result:?}");
        assert!(writes(&log.lock().unwrap()).is_empty());
    }

    #[tokio::test]
    async fn nothing_it_writes_mentions_twix() {
        for mock in [
            Mock::default(),
            Mock {
                branch_exists: true,
                ..Default::default()
            },
        ] {
            let (result, log) = run(mock).await;
            assert!(result.is_ok(), "{result:?}");
            for r in writes(&log) {
                let text = format!("{} {}", r.path, r.body.as_ref().unwrap());
                assert!(!text.to_lowercase().contains("twix"), "{text}");
            }
        }
    }

    #[tokio::test]
    async fn nothing_is_written_without_push_access_or_app_permission() {
        let mock = Mock {
            push: false,
            ..Default::default()
        };
        let (result, log) = run(mock).await;
        assert_eq!(result, Err(Refused::NoAccess));
        assert_eq!(log.len(), 1, "{log:?}");

        let (result, log) = run_with(Mock::default(), &snapshot(), app("read")).await;
        assert_eq!(result, Err(Refused::NoApp));
        assert!(log.is_empty(), "{log:?}");
    }

    #[tokio::test]
    async fn nothing_is_written_for_unknown_links_or_a_missing_section() {
        let mut snap = snapshot();
        snap.known.remove("denied.example/x");
        let (result, log) = run_with(Mock::default(), &snap, app("write")).await;
        assert_eq!(
            result,
            Err(Refused::UnknownLinks(vec![
                "https://denied.example/x".into()
            ]))
        );
        assert!(writes(&log).is_empty(), "{log:?}");

        let mock = Mock {
            base: BASE.replace("## Updates from Rust Community", "## Something else"),
            ..Default::default()
        };
        let (result, log) = run(mock).await;
        assert_eq!(result, Err(Refused::NoSection));
        assert!(writes(&log).is_empty(), "{log:?}");
    }

    #[tokio::test]
    async fn a_branch_with_commits_not_pushed_from_here_is_left_alone() {
        for pushed_head in [None, Some("someone-elses-fix".to_string())] {
            let mut snap = snapshot();
            snap.pushed_head = pushed_head;
            let mock = Mock {
                branch_exists: true,
                ..Default::default()
            };
            let (result, log) = run_with(mock, &snap, app("write")).await;
            assert_eq!(result, Err(Refused::BranchTaken(BRANCH.into())));
            assert!(writes(&log).is_empty(), "{log:?}");
        }
    }

    #[tokio::test]
    async fn nothing_is_written_when_it_differs_from_the_preview() {
        let (api, log) = serve(Mock::default()).await;
        let mut snap = snapshot();
        let expected = previewed(&api, &snap).await;
        snap.links[5].title = "Renamed since".into();
        let http = reqwest::Client::new();
        let result = open(&http, &api, TOKEN, Some(&app("write")), &snap, expected).await;
        assert_eq!(result, Err(Refused::Changed));
        assert!(writes(&log.lock().unwrap()).is_empty());
    }

    #[tokio::test]
    async fn a_failure_midway_leaves_the_ref_untouched() {
        let mock = Mock {
            fail_commit: Some(2),
            ..Default::default()
        };
        let (result, log) = run(mock).await;
        assert!(matches!(result, Err(Refused::Failed(_))), "{result:?}");
        assert!(
            !log.iter().any(|r| r.path.contains("/git/refs")
                || (r.path.ends_with("/pulls") && r.method == Method::POST)),
            "{log:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_pr_is_reported_after_the_branch_moved() {
        let mock = Mock {
            pr_status: StatusCode::UNPROCESSABLE_ENTITY,
            ..Default::default()
        };
        let (result, _) = run(mock).await;
        assert_eq!(
            result,
            Err(Refused::PrFailed {
                error: "422 Unprocessable Entity: nope".into(),
                head: "commit-3".into()
            })
        );
    }

    async fn run_fork(mock: Mock) -> (Result<Opened, Refused>, Vec<Request>) {
        run_fork_with(mock, snapshot()).await
    }

    async fn run_fork_with(mock: Mock, snap: Snapshot) -> (Result<Opened, Refused>, Vec<Request>) {
        let snap = Snapshot {
            target: Target::Fork("ed/this-week-in-rust".into()),
            ..snap
        };
        let (api, log) = serve(mock).await;
        let expected = previewed(&api, &snap).await;
        log.lock().unwrap().clear();
        let http = reqwest::Client::new();
        // No app on the TWIR repo: that's when the fork is used.
        let result = open(&http, &api, TOKEN, None, &snap, expected).await;
        let log = log.lock().unwrap().clone();
        (result, log)
    }

    #[tokio::test]
    async fn without_the_app_the_branch_goes_to_the_fork_and_the_editor_opens_the_pr() {
        let (result, log) = run_fork(Mock::default()).await;
        let opened = result.unwrap();
        assert_eq!(opened.number, None);
        assert_eq!(opened.head_sha, "commit-3");
        assert!(
            opened.url.starts_with(&format!(
                "https://github.com/rust-lang/this-week-in-rust/compare/main...ed:{BRANCH}?expand=1&title=Community+updates+for+issue+682&body="
            )),
            "{}",
            opened.url
        );
        // Every write goes to the fork, with the editor's token; no PR is created.
        let w = writes(&log);
        assert_eq!(w.len(), 7, "{w:?}");
        for r in &w {
            assert!(r.path.starts_with(FORK), "{r:?}");
            assert_eq!(r.auth.as_deref(), Some("Bearer user-token"), "{r:?}");
        }
        assert_eq!(
            w.last().unwrap().body,
            Some(json!({ "ref": format!("refs/heads/{BRANCH}"), "sha": "commit-3" }))
        );
        // The TWIR repo is only read, never with the editor's token.
        for r in log.iter().filter(|r| r.path.starts_with(REPO)) {
            assert_eq!(r.method, Method::GET, "{r:?}");
            assert_ne!(r.auth.as_deref(), Some("Bearer user-token"), "{r:?}");
        }
        // The open-PR lookup asks for the fork's branch.
        let pulls = log
            .iter()
            .find(|r| r.path == format!("{REPO}/pulls"))
            .unwrap();
        assert_eq!(
            pulls.query.as_deref(),
            Some(format!("head=ed:{BRANCH}&state=open").as_str())
        );
        let (tone, msg) = opened_message(
            &opened,
            &Target::Fork("ed/this-week-in-rust".into()),
            Some(1),
        );
        assert_eq!(tone, "ok");
        assert!(
            msg.starts_with("Pushed 3 commits to ed/this-week-in-rust."),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn a_fork_pr_already_open_is_updated_by_the_push() {
        let mock = Mock {
            branch_exists: true,
            open_pr: Some(9200),
            ..Default::default()
        };
        let (result, log) = run_fork(mock).await;
        let opened = result.unwrap();
        assert_eq!((opened.number, opened.new_pr), (Some(9200), false));
        let w = writes(&log);
        let last = w.last().unwrap();
        assert_eq!(
            (&last.method, last.path.as_str()),
            (
                &Method::PATCH,
                format!("{FORK}/git/refs/heads/{BRANCH}").as_str()
            )
        );
        assert!(w.iter().all(|r| r.path.starts_with(FORK)), "{w:?}");
    }

    #[tokio::test]
    async fn a_pr_someone_else_opened_from_the_fork_branch_is_refused() {
        let (result, log) = run_fork(Mock {
            open_pr: Some(9200),
            pr_author: "mallory",
            ..Default::default()
        })
        .await;
        assert_eq!(result, Err(Refused::ForeignPr(9200)));
        assert!(writes(&log).is_empty(), "{log:?}");
    }

    #[tokio::test]
    async fn no_second_section_pr_while_one_is_open() {
        let snap = Snapshot {
            open_section_pr: Some(9100),
            ..snapshot()
        };
        let (result, log) = run_fork_with(Mock::default(), snap).await;
        assert_eq!(result, Err(Refused::OtherPrOpen(9100)));
        assert!(writes(&log).is_empty(), "{log:?}");
    }

    #[tokio::test]
    async fn a_fork_branch_we_did_not_push_is_left_alone() {
        let snap = Snapshot {
            pushed_head: None,
            ..snapshot()
        };
        let mock = Mock {
            branch_exists: true,
            ..Default::default()
        };
        let (result, log) = run_fork_with(mock, snap).await;
        assert_eq!(result, Err(Refused::BranchTaken(BRANCH.into())));
        assert!(writes(&log).is_empty(), "{log:?}");
    }

    #[tokio::test]
    async fn each_way_a_fork_is_not_ready_is_named_and_nothing_is_written() {
        for (fork, why) in [
            (Fork::NoPush, "no push access to ed/this-week-in-rust"),
            (Fork::NoApp, "app not installed on ed"),
            (
                Fork::NotListed,
                "ed/this-week-in-rust not among the installation's repositories",
            ),
            (Fork::ReadOnly, "contents: write"),
        ] {
            let (result, log) = run_fork(Mock {
                fork,
                ..Default::default()
            })
            .await;
            let Err(Refused::NoFork { missing, .. }) = &result else {
                panic!("{result:?}");
            };
            assert!(
                missing.iter().any(|m| m.contains(why)),
                "{missing:?} vs {why}"
            );
            assert!(writes(&log).is_empty(), "{log:?}");
        }
    }

    #[tokio::test]
    async fn the_forks_default_branch_is_never_the_section_branch() {
        let (result, log) = run_fork(Mock {
            fork_default: BRANCH,
            ..Default::default()
        })
        .await;
        assert!(matches!(result, Err(Refused::Unsafe(_))), "{result:?}");
        assert!(writes(&log).is_empty(), "{log:?}");
    }

    #[test]
    fn the_preview_needs_a_saved_ready_check_of_this_fork() {
        let check = |fork: &str, missing: Vec<String>| github_app::ForkCheck {
            checked_at: chrono::Utc::now(),
            fork: fork.into(),
            missing,
        };
        let fork = "ed/this-week-in-rust";
        let ready = stored_fork_missing(Some(check("Ed/This-Week-In-Rust", vec![])), fork);
        assert_eq!(ready, Vec::<String>::new());
        assert_eq!(stored_fork_missing(None, fork), ["not checked yet"]);
        assert_eq!(
            stored_fork_missing(Some(check("ed/other", vec![])), fork),
            ["not checked yet"]
        );
        assert_eq!(
            stored_fork_missing(Some(check(fork, vec!["no push access".into()])), fork),
            ["no push access"]
        );
    }

    #[test]
    fn head_keys_ignore_case_and_keep_the_twir_repos_old_key() {
        assert_eq!(
            head_key("Ed/This-Week-In-Rust", BRANCH),
            head_key("ed/this-week-in-rust", BRANCH)
        );
        assert_ne!(
            head_key("ed/this-week-in-rust", BRANCH),
            head_key(github::repo(), BRANCH)
        );
        assert_eq!(
            head_key(&github::repo().to_uppercase(), BRANCH),
            format!("section_pr_head:{BRANCH}")
        );
    }

    #[test]
    fn the_twir_repo_wins_once_the_app_can_open_the_pr_there() {
        assert_eq!(Target::pick(Some(&app("write")), "ed"), Target::Upstream);
        let fork = Target::Fork("ed/this-week-in-rust".into());
        assert_eq!(Target::pick(Some(&app("read")), "ed"), fork);
        assert_eq!(Target::pick(None, "ed"), fork);
    }

    #[tokio::test]
    async fn nothing_is_written_without_a_fork_the_app_can_push_to() {
        let (result, log) = run_fork(Mock {
            fork: Fork::Missing,
            ..Default::default()
        })
        .await;
        assert_eq!(
            result,
            Err(Refused::NoFork {
                fork: "ed/this-week-in-rust".into(),
                missing: vec![format!(
                    "no fork of {} at ed/this-week-in-rust",
                    github::repo()
                )],
            })
        );
        assert!(writes(&log).is_empty(), "{log:?}");
    }

    #[test]
    fn already_matching_file_needs_no_commit() {
        let mut snap = snapshot();
        snap.links.retain(|l| l.source == Source::Item(1));
        snap.links[0].proposal = None;
        let base = snap.apply(BASE).unwrap();
        snap.known.remove("denied.example/x");
        let (replay, final_content) = plan(&base, &snap).unwrap();
        assert!(replay.is_empty());
        assert_eq!(final_content, base);
    }

    #[test]
    fn preview_page_shows_diff_commits_and_approvals() {
        let snap = snapshot();
        let me = db::User {
            id: 1,
            github_login: "ed".into(),
            role: db::Role::Editor,
        };
        let page = PreviewPage {
            me,
            number: Some(682),
            recorded: None,
            blocked: None,
            preview: Some(Preview {
                fork: None,
                fingerprint: "0123456789abcdef".into(),
                branch: snap.branch(),
                branch_exists: false,
                default_branch: "main".into(),
                open_pr: None,
                diff: diff(&["## A\n", "* <old>\n"], &["## A\n", "* new\n"]),
                commits: vec![CommitView {
                    author: Some("Alice <alice@example.com>".into()),
                    date: "2026-12-10T08:00:00Z".into(),
                    message: "Add Alice's post".into(),
                    adds: Some("Alice's post".into()),
                }],
                approve: snap.unapproved().cloned().collect(),
            }),
        };
        let html = page.render().unwrap();
        assert!(
            html.contains(r#"<span class="del">- * &#60;old&#62;</span>"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<span class="add">+ * new</span>"#),
            "{html}"
        );
        assert!(html.contains("Alice &#60;alice@example.com&#62;"), "{html}");
        assert!(
            html.contains("You'll approve 3 links nobody voted on"),
            "{html}"
        );
        assert!(
            html.contains(r#"name="fingerprint" value="0123456789abcdef""#),
            "{html}"
        );
    }

    #[test]
    fn diff_marks_added_and_removed_lines() {
        let d = diff(&["a\n", "b\n", "c\n"], &["a\n", "c\n", "d\n"]);
        let got: Vec<String> = d.iter().map(|l| format!("{}{}", l.sign, l.text)).collect();
        assert_eq!(got, [" a", "-b", " c", "+d"]);
    }

    #[test]
    fn diff_keeps_context_around_changes_only() {
        let a: Vec<String> = (0..20).map(|i| format!("{i}\n")).collect();
        let mut b = a.clone();
        b[10] = "ten\n".into();
        let a: Vec<&str> = a.iter().map(String::as_str).collect();
        let b: Vec<&str> = b.iter().map(String::as_str).collect();
        let got: Vec<String> = around_changes(diff(&a, &b))
            .iter()
            .map(|l| format!("{}{}", l.sign, l.text))
            .collect();
        assert_eq!(
            got,
            [
                "…7 unchanged lines",
                " 7",
                " 8",
                " 9",
                "-10",
                "+ten",
                " 11",
                " 12",
                " 13",
                "…6 unchanged lines"
            ]
        );
    }

    #[test]
    fn purpose_round_trips_and_rejects_garbage() {
        let p = Pending {
            issue_id: 7,
            fingerprint: 0x0123_4567_89ab_cdef,
        };
        assert_eq!(Pending::parse(&p.purpose()), Some(p));
        for bad in [
            "section-pr:7",
            "section-pr:0:0123456789abcdef",
            "section-pr:7:0123",
            "section-pr:7:0123456789abcdeg",
            "close-pr:7:0123456789abcdef",
        ] {
            assert_eq!(Pending::parse(bad), None, "{bad}");
        }
    }
}
