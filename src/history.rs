//! Recovers who submitted which link from rust-lang/this-week-in-rust PRs. Git supplies the lines
//! each commit added (no API cost); GraphQL supplies PR state, commit authors and the closing
//! comment. Runs with the requesting admin's GitHub token, held in memory for this job only,
//! or with the server's read-only token after a section PR merged.

use std::{collections::HashSet, path::Path, sync::PoisonError, time::Duration};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;

use crate::{
    AppState, git,
    github::{self, Auth},
    job, links,
    store::{self, PrState},
    twir,
};

const SINCE_KEY: &str = "pr_scan_since";
/// When a section PR last merged: a scan is due until one that started later succeeds.
const DUE_KEY: &str = "pr_scan_due";
/// When the server last started a due scan: a failing one is retried hourly, not every sync.
const TRIED_KEY: &str = "pr_scan_due_tried";

/// `token` is the admin's; None uses the server token (`Auth::Public`).
/// False if a scan was already running.
pub fn spawn(state: AppState, token: Option<String>, by: &str) -> bool {
    let status = state.pr_scan.clone();
    let started = job::spawn(&status, "PR scan", async move {
        let auth = token.as_deref().map_or(Auth::Public, Auth::User);
        run(&state, auth, false).await
    });
    if started {
        crate::metrics::pr_scan_started();
        tracing::info!(%by, "PR scan started");
    }
    started
}

/// Marks a scan as due: a section PR merged, and its links get their approver from the scan.
pub async fn mark_due(conn: &mut store::Conn) -> Result<()> {
    store::app_state_set(conn, DUE_KEY, &Utc::now().to_rfc3339()).await
}

/// Whether a scan is owed after a section PR merge.
#[derive(Debug, PartialEq, Eq)]
pub enum Due {
    No,
    /// The last try failed less than an hour ago: retry at this time.
    Later(DateTime<Utc>),
    Now,
}

/// A scan is due once a section PR merged after the last successful scan started; a failed try
/// waits an hour, unless another merge came in since. Never before an admin's first scan: that
/// one reads every PR, which isn't for the server token.
pub async fn scan_due(conn: &mut store::Conn) -> Result<Due> {
    let due = store::app_state_get(conn, DUE_KEY).await?;
    let since = store::app_state_get(conn, SINCE_KEY).await?;
    let tried = store::app_state_get(conn, TRIED_KEY).await?;
    Ok(is_due(
        due.as_deref(),
        since.as_deref(),
        tried.as_deref(),
        Utc::now(),
    ))
}

/// Records that a due scan was started.
pub async fn mark_tried(conn: &mut store::Conn) -> Result<()> {
    store::app_state_set(conn, TRIED_KEY, &Utc::now().to_rfc3339()).await
}

fn is_due(due: Option<&str>, since: Option<&str>, tried: Option<&str>, now: DateTime<Utc>) -> Due {
    let at = |s: &str| DateTime::parse_from_rfc3339(s).ok();
    let (Some(due), Some(since)) = (due.and_then(at), since.and_then(at)) else {
        return Due::No;
    };
    if since > due {
        return Due::No;
    }
    let retry = tried
        .and_then(at)
        .filter(|t| *t >= due)
        .map(|t| t.with_timezone(&Utc) + chrono::Duration::hours(1));
    match retry {
        Some(retry) if now <= retry => Due::Later(retry),
        _ => Due::Now,
    }
}

fn progress(state: &AppState, message: String) {
    state
        .pr_scan
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .message = Some(message);
}

/// `full` rescans every PR and replaces all rows, dropping ones current rules no longer produce.
pub async fn run(state: &AppState, auth: Auth<'_>, full: bool) -> Result<String> {
    let started = Utc::now();
    let since = if full {
        None
    } else {
        let mut conn = state.pool.get().await?;
        store::app_state_get(&mut conn, SINCE_KEY)
            .await?
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|d| d.with_timezone(&Utc))
    };

    progress(state, "Reading PRs from GitHub…".into());
    let prs = fetch_prs(state, auth, since).await?;
    if prs.is_empty() {
        let mut conn = state.pool.get().await?;
        store::app_state_set(&mut conn, SINCE_KEY, &started.to_rfc3339()).await?;
        return Ok("No PRs changed since the last scan.".into());
    }

    progress(
        state,
        format!("Fetching git history for {} PRs…", prs.len()),
    );
    let dir = std::env::temp_dir().join("twix-pr-scan");
    let result = scan(state, &dir, &prs).await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    let rows = result?;

    progress(state, format!("Saving {} link submissions…", rows.len()));
    let mut conn = state.pool.get().await?;
    let numbers: Vec<i32> = prs.iter().map(|p| p.number).collect();
    let only = since.is_some().then_some(&numbers[..]);
    store::replace_pr_submissions(&mut conn, only, &rows).await?;
    store::app_state_set(&mut conn, SINCE_KEY, &started.to_rfc3339()).await?;

    let rejected = rows
        .iter()
        .filter(|r| r.pr_state == PrState::Closed)
        .count();
    let scope = if since.is_some() { "changed " } else { "" };
    Ok(format!(
        "Scanned {} {scope}PRs: {} link submissions recorded, {rejected} from closed PRs.",
        prs.len(),
        rows.len()
    ))
}

async fn scan(state: &AppState, dir: &Path, prs: &[Pr]) -> Result<Vec<store::NewPrSubmission>> {
    fetch_repo(dir).await?;

    // A section commit merges contributor PRs into main: read it against main, its first
    // parent. Any other merge commit (a contributor updating their branch) shows nothing. Also
    // a merged section branch twix never recorded, e.g. one opened by hand after a failed open.
    let (mut section_heads, section_numbers) = {
        let mut conn = state.pool.get().await?;
        (
            store::section_pr_heads(&mut conn).await?,
            store::section_pr_numbers(&mut conn).await?,
        )
    };
    section_heads.extend(
        prs.iter()
            // A recorded one's section commit is known; its head may be a later branch update.
            .filter(|p| !section_numbers.contains(&p.number))
            .filter(|p| p.merged_by.is_some())
            .filter(|p| {
                p.head_ref_name
                    .starts_with(crate::section_pr::BRANCH_PREFIX)
            })
            .map(|p| p.head_ref_oid.clone()),
    );
    let (mut oids, mut section_oids): (Vec<&str>, Vec<&str>) = (Vec::new(), Vec::new());
    let mut seen = HashSet::new();
    for pr in prs {
        if let Some(total) = pr.commits.total_count
            && total > 120
        {
            tracing::warn!(
                pr = pr.number,
                total,
                "PR has over 120 commits: middle ones not read"
            );
        }
        for c in pr.commits() {
            let oid = c.commit.oid.as_str();
            if seen.insert(oid) {
                if section_heads.contains(oid) {
                    section_oids.push(oid);
                } else {
                    oids.push(oid);
                }
            }
        }
    }
    progress(
        state,
        format!(
            "Reading the links added by {} commits…",
            oids.len() + section_oids.len()
        ),
    );
    let sections = community_sections(state).await?;
    let mut added = git::added_links(dir, &oids, &sections, false).await?;
    if !section_oids.is_empty() {
        added.extend(git::added_links(dir, &section_oids, &sections, true).await?);
    }

    let mut rows = Vec::new();
    let mut keys = HashSet::new();
    for pr in prs {
        let pr_author = pr.author.as_ref().map(|a| a.login.as_str());
        let merged_by = pr.merged_by.as_ref().map(|m| m.login.to_lowercase());
        let reason = (pr.state == PrState::Closed)
            .then(|| closing_reason(pr))
            .flatten();
        for c in pr.commits() {
            let Some((lines, bulk)) = added.get(&c.commit.oid) else {
                continue;
            };
            let commit_author = c
                .commit
                .author
                .as_ref()
                .and_then(|a| a.user.as_ref())
                .map(|u| u.login.as_str());
            // Section PRs' rows are reworked when stored: store::compile_section_rows.
            let login = credited(pr.state, merged_by.is_some(), pr_author, commit_author);
            for l in lines {
                let Some(link) = links::parse(&l.url) else {
                    continue;
                };
                if !keys.insert((link.key.clone(), pr.number)) {
                    continue;
                }
                rows.push(store::NewPrSubmission {
                    url_key: link.key,
                    url: link.url,
                    title: l.title.clone(),
                    domain: link.domain,
                    github_login: login.clone(),
                    pr_number: pr.number,
                    pr_state: pr.state,
                    reason: reason.clone(),
                    pr_created_at: pr.created_at,
                    pr_author: pr_author.unwrap_or("ghost").to_lowercase(),
                    merged_by: merged_by.clone(),
                    bulk: *bulk,
                    commit_oid: Some(c.commit.oid.clone()),
                    pr_merged_at: pr.merged_at,
                });
            }
        }
    }
    Ok(rows)
}

/// Headings links of the community section sit under, lowercased: every category ever imported
/// plus the section's own names, for issues without categories.
pub(crate) async fn community_sections(state: &AppState) -> Result<HashSet<String>> {
    let mut conn = state.pool.get().await?;
    let mut set: HashSet<String> = store::categories(&mut conn)
        .await?
        .into_iter()
        .map(|c| c.to_lowercase())
        .collect();
    set.extend(twir::SECTIONS.iter().map(ToString::to_string));
    Ok(set)
}

/// Who a commit's links are credited to. Merged batch PRs by editors carry contributors'
/// commits, so the commit author gets the credit; elsewhere anyone can forge a commit author, so
/// the PR author does. A PR that GitHub marked merged because a batch PR carried its commits has
/// no merger: it counts like an unmerged one here.
fn credited(
    state: PrState,
    has_merger: bool,
    pr_author: Option<&str>,
    commit_author: Option<&str>,
) -> String {
    if state == PrState::Merged && has_merger {
        commit_author.or(pr_author)
    } else {
        pr_author
    }
    .unwrap_or("ghost")
    .to_lowercase()
}

/// Last comment by someone other than the PR's author or a bot: usually the editor's reason.
fn closing_reason(pr: &Pr) -> Option<String> {
    let author = pr.author.as_ref().map(|a| a.login.as_str());
    pr.comments
        .nodes
        .iter()
        .rev()
        .find(|c| {
            c.author
                .as_ref()
                .is_some_and(|a| Some(a.login.as_str()) != author && !a.login.ends_with("[bot]"))
        })
        .map(|c| truncate(c.body.trim(), 500))
}

fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

// ---------- git ----------

/// Bare repo holding every PR's head, closed ones included: ~35 MB, a few seconds.
async fn fetch_repo(dir: &Path) -> Result<()> {
    let _ = tokio::fs::remove_dir_all(dir).await;
    git::init_bare(dir).await?;
    git::git(
        dir,
        &[
            "fetch",
            "-q",
            "--no-tags",
            &git::repo_url(),
            "+refs/pull/*/head:refs/pull/*",
        ],
    )
    .await
}

// ---------- GitHub GraphQL ----------

const QUERY: &str = r"query($owner: String!, $name: String!, $cursor: String, $first: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: $first, after: $cursor, orderBy: {field: UPDATED_AT, direction: DESC}) {
      pageInfo { hasNextPage endCursor }
      nodes {
        number state createdAt updatedAt mergedAt headRefName headRefOid
        author { login }
        mergedBy { login }
        commits(first: 60) { totalCount nodes { commit { oid author { user { login } } } } }
        tail: commits(last: 60) { nodes { commit { oid author { user { login } } } } }
        comments(last: 3) { nodes { author { login } body } }
      }
    }
  }
}";

#[derive(Deserialize)]
struct Gql {
    data: Option<Data>,
    errors: Option<Vec<GqlError>>,
}
#[derive(Deserialize)]
struct GqlError {
    message: String,
}
#[derive(Deserialize)]
struct Data {
    repository: Repo,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repo {
    pull_requests: PrPage,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrPage {
    page_info: PageInfo,
    nodes: Vec<Pr>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pr {
    number: i32,
    state: PrState,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    merged_at: Option<DateTime<Utc>>,
    author: Option<Login>,
    merged_by: Option<Login>,
    #[serde(default)]
    head_ref_name: String,
    #[serde(default)]
    head_ref_oid: String,
    commits: Nodes<CommitNode>,
    /// The last commits too: a section PR's editor commit comes after up to one per link.
    tail: Nodes<CommitNode>,
    comments: Nodes<Comment>,
}

impl Pr {
    /// Its first and last 60 commits, in order, each once.
    fn commits(&self) -> impl Iterator<Item = &CommitNode> {
        let head: HashSet<&str> = self
            .commits
            .nodes
            .iter()
            .map(|c| c.commit.oid.as_str())
            .collect();
        self.commits.nodes.iter().chain(
            self.tail
                .nodes
                .iter()
                .filter(move |c| !head.contains(c.commit.oid.as_str())),
        )
    }
}
#[derive(Deserialize)]
struct Login {
    login: String,
}
#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
    #[serde(rename = "totalCount", default)]
    total_count: Option<usize>,
}
#[derive(Deserialize)]
struct CommitNode {
    commit: Commit,
}
#[derive(Deserialize)]
struct Commit {
    oid: String,
    author: Option<CommitAuthor>,
}
#[derive(Deserialize)]
struct CommitAuthor {
    user: Option<Login>,
}
#[derive(Deserialize)]
struct Comment {
    author: Option<Login>,
    body: String,
}

/// PRs updated since `since` (all when None), newest first.
async fn fetch_prs(
    state: &AppState,
    auth: Auth<'_>,
    since: Option<DateTime<Utc>>,
) -> Result<Vec<Pr>> {
    // GitHub times out on pages heavy with commits, unpredictably: shrink on failure, regrow.
    let (min, max) = (5, 50);
    let mut first = 25;
    let mut ok_streak = 0;
    let mut failures = 0;
    let mut prs = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let Some(page) = graphql_page(state, auth, cursor.as_deref(), first).await? else {
            failures += 1;
            if failures > 8 {
                bail!("GitHub keeps timing out; try again later");
            }
            first = (first / 2).max(min);
            ok_streak = 0;
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };
        failures = 0;
        ok_streak += 1;
        if ok_streak >= 4 {
            first = (first * 2).min(max);
            ok_streak = 0;
        }
        for pr in page.nodes {
            if since.is_some_and(|s| pr.updated_at < s) {
                return Ok(prs);
            }
            prs.push(pr);
        }
        progress(state, format!("Reading PRs from GitHub… {}", prs.len()));
        if !page.page_info.has_next_page {
            return Ok(prs);
        }
        cursor = page.page_info.end_cursor;
    }
}

/// None when GitHub failed transiently (timeouts, 5xx).
async fn graphql_page(
    state: &AppState,
    auth: Auth<'_>,
    cursor: Option<&str>,
    first: u32,
) -> Result<Option<PrPage>> {
    let body = json!({ "query": QUERY, "variables": {
        "owner": github::owner(), "name": github::name(), "cursor": cursor, "first": first
    } });
    let url = format!("{}/graphql", github::API);
    let res = match github::request(&state.http, reqwest::Method::POST, &url, auth)
        .timeout(Duration::from_secs(30))
        .json(&body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, first, "GraphQL request failed");
            return Ok(None);
        }
    };
    if res.status().is_server_error() {
        tracing::warn!(status = %res.status(), first, "GraphQL page failed");
        return Ok(None);
    }
    if res.status() == reqwest::StatusCode::UNAUTHORIZED {
        bail!("GitHub rejected the token; start the scan again");
    }
    let gql: Gql = res.error_for_status()?.json().await?;
    if let Some(errors) = gql.errors {
        let msgs: Vec<_> = errors.into_iter().map(|e| e.message).collect();
        // Resource limits come back as errors on a 200; treat them like timeouts.
        if msgs
            .iter()
            .any(|m| m.contains("timeout") || m.contains("Something went wrong"))
        {
            tracing::warn!(errors = ?msgs, first, "GraphQL page failed");
            return Ok(None);
        }
        bail!("GitHub GraphQL: {}", msgs.join("; "));
    }
    Ok(Some(
        gql.data
            .context("GraphQL response without data")?
            .repository
            .pull_requests,
    ))
}

#[cfg(test)]
mod tests {
    use super::{Due, Pr, PrState, credited, is_due, truncate};

    #[test]
    fn a_prs_first_and_last_commits_come_once_each_in_order() {
        let commits = |oids: &[&str]| {
            let nodes: Vec<_> = oids
                .iter()
                .map(|o| serde_json::json!({ "commit": { "oid": o, "author": null } }))
                .collect();
            serde_json::json!({ "nodes": nodes })
        };
        let pr: Pr = serde_json::from_value(serde_json::json!({
            "number": 1, "state": "MERGED",
            "createdAt": "2026-12-16T00:00:00Z", "updatedAt": "2026-12-16T00:00:00Z",
            "author": null, "mergedBy": null,
            "commits": commits(&["a", "b", "c"]),
            "tail": commits(&["c", "d"]),
            "comments": { "nodes": [] }
        }))
        .unwrap();
        let oids: Vec<&str> = pr.commits().map(|c| c.commit.oid.as_str()).collect();
        assert_eq!(oids, ["a", "b", "c", "d"]);
    }

    #[test]
    fn a_scan_is_due_until_one_starts_after_the_merge() {
        let (early, late) = ("2026-12-16T10:00:00Z", "2026-12-16T11:00:00Z");
        let now = |s: &str| s.parse::<chrono::DateTime<chrono::Utc>>().unwrap();
        let at = now("2026-12-16T11:30:00Z");
        assert_eq!(is_due(None, Some(early), None, at), Due::No);
        assert_eq!(is_due(Some(early), None, None, at), Due::No);
        assert_eq!(is_due(Some(late), Some(early), None, at), Due::Now);
        assert_eq!(is_due(Some(early), Some(late), None, at), Due::No);
        // A failed try waits an hour, unless another merge came in since.
        let tried = "2026-12-16T11:10:00Z";
        assert_eq!(
            is_due(Some(late), Some(early), Some(tried), at),
            Due::Later(now("2026-12-16T12:10:00Z"))
        );
        assert_eq!(
            is_due(
                Some(late),
                Some(early),
                Some(tried),
                now("2026-12-16T12:11:00Z")
            ),
            Due::Now
        );
        assert_eq!(
            is_due(Some("2026-12-16T11:20:00Z"), Some(early), Some(tried), at),
            Due::Now
        );
    }

    #[test]
    fn merged_prs_credit_commit_authors_others_the_pr_author() {
        let m = PrState::Merged;
        assert_eq!(credited(m, true, Some("Ed"), Some("Alice")), "alice");
        assert_eq!(credited(m, true, Some("Ed"), None), "ed");
        // Marked merged because a batch PR carried its commit: the PR author, not the commit's.
        assert_eq!(credited(m, false, Some("Bob"), Some("Alice")), "bob");
        assert_eq!(
            credited(PrState::Closed, false, Some("Bob"), Some("Alice")),
            "bob"
        );
        assert_eq!(credited(PrState::Open, false, None, None), "ghost");
    }

    #[test]
    fn truncates_on_char_boundaries() {
        assert_eq!(truncate("héllo", 2), "hé…");
        assert_eq!(truncate("hi", 5), "hi");
    }
}
