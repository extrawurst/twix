//! Recovers who submitted which link from rust-lang/this-week-in-rust PRs. Git supplies the lines
//! each commit added (no API cost); GraphQL supplies PR state, commit authors and the closing
//! comment. Runs with the requesting admin's GitHub token, held in memory for this job only.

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

pub fn spawn(state: AppState, token: String, by: &str) {
    tracing::info!(%by, "PR scan started");
    let status = state.pr_scan.clone();
    job::spawn(&status, "PR scan", async move {
        run(&state, &token, false).await
    });
}

fn progress(state: &AppState, message: String) {
    state
        .pr_scan
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .message = Some(message);
}

/// `full` rescans every PR and replaces all rows, dropping ones current rules no longer produce.
pub async fn run(state: &AppState, token: &str, full: bool) -> Result<String> {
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
    let mut prs = fetch_prs(state, token, since).await?;
    // Section PRs carry the editors' finished section, not suggestions.
    let section = store::section_pr_numbers(&mut *state.pool.get().await?).await?;
    prs.retain(|p| !section.contains(&p.number));
    if prs.is_empty() {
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

    let mut oids: Vec<&str> = Vec::new();
    let mut seen = HashSet::new();
    for pr in prs {
        for c in &pr.commits.nodes {
            if seen.insert(c.commit.oid.as_str()) {
                oids.push(&c.commit.oid);
            }
        }
    }
    progress(
        state,
        format!("Reading the links added by {} commits…", oids.len()),
    );
    let sections = community_sections(state).await?;
    let added = git::added_links(dir, &oids, &sections).await?;

    let mut rows = Vec::new();
    let mut keys = HashSet::new();
    for pr in prs {
        let pr_author = pr.author.as_ref().map(|a| a.login.as_str());
        let merged_by = pr.merged_by.as_ref().map(|m| m.login.to_lowercase());
        let reason = (pr.state == PrState::Closed)
            .then(|| closing_reason(pr))
            .flatten();
        for c in &pr.commits.nodes {
            let Some((lines, bulk)) = added.get(&c.commit.oid) else {
                continue;
            };
            // Merged batch PRs by editors carry contributors' commits, so the commit author gets
            // the credit; elsewhere anyone can forge a commit author, so the PR author does.
            let commit_author = c
                .commit
                .author
                .as_ref()
                .and_then(|a| a.user.as_ref())
                .map(|u| u.login.as_str());
            let login = if pr.state == PrState::Merged {
                commit_author.or(pr_author)
            } else {
                pr_author
            }
            .unwrap_or("ghost")
            .to_lowercase();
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
        number state createdAt updatedAt
        author { login }
        mergedBy { login }
        commits(first: 60) { nodes { commit { oid author { user { login } } } } }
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
    author: Option<Login>,
    merged_by: Option<Login>,
    commits: Nodes<CommitNode>,
    comments: Nodes<Comment>,
}
#[derive(Deserialize)]
struct Login {
    login: String,
}
#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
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
async fn fetch_prs(state: &AppState, token: &str, since: Option<DateTime<Utc>>) -> Result<Vec<Pr>> {
    // GitHub times out on pages heavy with commits, unpredictably: shrink on failure, regrow.
    let (min, max) = (5, 50);
    let mut first = 25;
    let mut ok_streak = 0;
    let mut failures = 0;
    let mut prs = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let Some(page) = graphql_page(state, token, cursor.as_deref(), first).await? else {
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
    token: &str,
    cursor: Option<&str>,
    first: u32,
) -> Result<Option<PrPage>> {
    let body = json!({ "query": QUERY, "variables": {
        "owner": github::owner(), "name": github::name(), "cursor": cursor, "first": first
    } });
    let url = format!("{}/graphql", github::API);
    let res = match github::request(&state.http, reqwest::Method::POST, &url, Auth::User(token))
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
        bail!("GitHub rejected the sign-in token; start the scan again");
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
    use super::truncate;

    #[test]
    fn truncates_on_char_boundaries() {
        assert_eq!(truncate("héllo", 2), "hé…");
        assert_eq!(truncate("hi", 5), "hi");
    }
}
