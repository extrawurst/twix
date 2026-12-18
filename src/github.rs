//! The GitHub API: which repo, and the one request builder every call goes through.

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, de::DeserializeOwned};

use crate::{AppState, store::PrState};

pub mod app;
#[cfg(test)]
pub mod mock;
pub mod write;

/// Base URL for calls that take it as a parameter, so tests can point them at a mock.
pub const API: &str = "https://api.github.com";
pub const DEFAULT_REPO: &str = "rust-lang/this-week-in-rust";

/// The TWIR repo as "owner/name". `TWIR_REPO` overrides it, e.g. with a fork for testing.
#[allow(
    clippy::panic,
    reason = "a malformed TWIR_REPO is a deploy error, not a request error"
)]
pub fn repo() -> &'static str {
    static REPO: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    REPO.get_or_init(|| {
        let valid = |s: &str| {
            let ok = |p: &str| {
                !p.is_empty()
                    && p.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            };
            s.split_once('/').is_some_and(|(o, n)| ok(o) && ok(n))
        };
        match std::env::var("TWIR_REPO") {
            Ok(r) if valid(r.trim()) => r.trim().to_owned(),
            Ok(r) if !r.trim().is_empty() => panic!("TWIR_REPO must be owner/name, got {r:?}"),
            _ => DEFAULT_REPO.to_owned(),
        }
    })
}

pub fn owner() -> &'static str {
    repo().split_once('/').map_or("", |(o, _)| o)
}

pub fn name() -> &'static str {
    repo().split_once('/').map_or("", |(_, n)| n)
}

pub fn repo_api() -> String {
    format!("{API}/repos/{}", repo())
}

/// The configured read-only token; an empty `GITHUB_TOKEN=` line counts as unset.
pub fn configured_token() -> Option<String> {
    std::env::var("GITHUB_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty())
}

/// GitHub's answer when it last rejected `GITHUB_TOKEN`; reads then go out without it.
static TOKEN_REJECTED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Why GitHub rejects the configured token, if it does. Tokens expire (at most a year for
/// rust-lang), so this is shown in the UI rather than only logged.
pub fn token_rejected() -> Option<String> {
    TOKEN_REJECTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn set_token_rejected(why: Option<String>) {
    *TOKEN_REJECTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = why;
}

/// GitHub's text for a 401 to a request sent with `auth`. When that request carried the server
/// token, it's marked rejected right away instead of at the next token check.
/// `token_sent`: whether the request carried the server token.
pub async fn unauthorized(auth: Auth<'_>, token_sent: bool, res: reqwest::Response) -> String {
    let why = describe(res).await;
    if blames_server_token(auth, token_sent) {
        tracing::error!(%why, "GitHub rejects GITHUB_TOKEN; reading without it");
        set_token_rejected(Some(why.clone()));
    }
    why
}

/// Once rejected the token isn't sent, so a later 401 mustn't replace GitHub's reason.
fn blames_server_token(auth: Auth<'_>, token_sent: bool) -> bool {
    matches!(auth, Auth::Public) && token_sent
}

/// The read-only token for public reads, unless GitHub rejected it.
pub fn token() -> Option<String> {
    configured_token().filter(|_| token_rejected().is_none())
}

/// Asks GitHub whether the configured token can read the repo, and records the answer.
pub async fn check_token(http: &reqwest::Client, api: &str) {
    let Some(token) = configured_token() else {
        return;
    };
    match token_answer(http, api, &token).await {
        TokenAnswer::Rejected(why) => {
            tracing::error!(%why, "GitHub rejects GITHUB_TOKEN; reading without it");
            set_token_rejected(Some(why));
        }
        TokenAnswer::Accepted => {
            if token_rejected().is_some() {
                tracing::info!("GitHub accepts GITHUB_TOKEN again");
            }
            set_token_rejected(None);
        }
        TokenAnswer::Unknown => {}
    }
}

#[derive(Debug, PartialEq)]
enum TokenAnswer {
    Accepted,
    Rejected(String),
    /// Network trouble, a rate limit or a server error: says nothing about the token.
    Unknown,
}

/// 401, or a 403 that isn't a rate limit, rejects the token.
async fn token_answer(http: &reqwest::Client, api: &str, token: &str) -> TokenAnswer {
    let url = format!("{api}/repos/{}", repo());
    let res = match base(http, reqwest::Method::GET, &url)
        .bearer_auth(token)
        .send()
        .await
    {
        Ok(res) => res,
        Err(e) => {
            tracing::warn!(error = %net(e), "GITHUB_TOKEN check failed");
            return TokenAnswer::Unknown;
        }
    };
    let status = res.status();
    let rate_limited = res
        .headers()
        .get("x-ratelimit-remaining")
        .is_some_and(|v| v == "0");
    if status == reqwest::StatusCode::UNAUTHORIZED
        || (status == reqwest::StatusCode::FORBIDDEN && !rate_limited)
    {
        TokenAnswer::Rejected(describe(res).await)
    } else if status.is_success() {
        TokenAnswer::Accepted
    } else {
        TokenAnswer::Unknown
    }
}

/// Whose credentials a GitHub API request carries. Grep `Auth::User` for every use of a
/// signed-in user's token.
#[derive(Clone, Copy)]
pub enum Auth<'a> {
    /// Public data: the optional read-only server `GITHUB_TOKEN`, else unauthenticated.
    Public,
    /// A user's OAuth token, held in memory for one request or job and never stored.
    User(&'a str),
}

/// A GET. Writes are only in `write`; the one GraphQL read is `pr_history`.
pub fn request(http: &reqwest::Client, url: &str, auth: Auth<'_>) -> reqwest::RequestBuilder {
    build(http, reqwest::Method::GET, url, auth)
}

/// The PR history scan's one GraphQL read (parsed in `history`). The query is fixed here, so
/// no caller can send a mutation.
const PR_HISTORY_QUERY: &str = r"query($owner: String!, $name: String!, $cursor: String, $first: Int!) {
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

/// A page of the TWIR repo's PRs, newest update first, after `cursor`, and whether the request
/// carries the server token (for `unauthorized`).
pub fn pr_history(
    http: &reqwest::Client,
    auth: Auth<'_>,
    cursor: Option<&str>,
    first: u32,
) -> (reqwest::RequestBuilder, bool) {
    let body = serde_json::json!({ "query": PR_HISTORY_QUERY, "variables": {
        "owner": owner(), "name": name(), "cursor": cursor, "first": first
    } });
    let (req, token_sent) =
        build_noting_token(http, reqwest::Method::POST, &format!("{API}/graphql"), auth);
    (req.json(&body), token_sent)
}

/// Every GitHub API request goes through here (the OAuth code exchange in auth.rs aside).
fn build(
    http: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    auth: Auth<'_>,
) -> reqwest::RequestBuilder {
    build_noting_token(http, method, url, auth).0
}

/// `build`, plus whether it attached the server token.
fn build_noting_token(
    http: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    auth: Auth<'_>,
) -> (reqwest::RequestBuilder, bool) {
    let req = base(http, method, url);
    match auth {
        // The server token lifts the 60 requests/hour limit for unauthenticated calls.
        Auth::Public => match token() {
            Some(token) => (req.bearer_auth(token), true),
            None => (req, false),
        },
        Auth::User(token) => (req.bearer_auth(token), false),
    }
}

fn base(http: &reqwest::Client, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
    http.request(method, url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
}

// Below, errors are text for the editor: GitHub's status and message, or a URL-less network error.

fn net(e: reqwest::Error) -> String {
    e.without_url().to_string()
}

/// Status and GitHub's own message, e.g. "403 Forbidden: Resource not accessible by integration".
async fn describe(res: reqwest::Response) -> String {
    let status = res.status();
    let message = res
        .json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|v| v.get("message")?.as_str().map(str::to_string));
    match message {
        Some(m) => format!("{status}: {m}"),
        None => status.to_string(),
    }
}

/// Sends `req`; a non-2xx answer is an error.
async fn send(req: reqwest::RequestBuilder) -> Result<reqwest::Response, String> {
    let res = req.send().await.map_err(net)?;
    if !res.status().is_success() {
        return Err(describe(res).await);
    }
    Ok(res)
}

/// A GET's JSON; any non-2xx answer is an error.
pub async fn get_json<T: DeserializeOwned>(
    http: &reqwest::Client,
    url: &str,
    auth: Auth<'_>,
) -> Result<T, String> {
    let res = send(request(http, url, auth)).await?;
    res.json().await.map_err(net)
}

/// A GET's JSON; None for 404, or 422 (GitHub's answer for an unknown commit).
pub async fn get_optional<T: DeserializeOwned>(
    http: &reqwest::Client,
    url: &str,
    auth: Auth<'_>,
) -> Result<Option<T>, String> {
    let res = request(http, url, auth).send().await.map_err(net)?;
    if matches!(
        res.status(),
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::UNPROCESSABLE_ENTITY
    ) {
        return Ok(None);
    }
    if !res.status().is_success() {
        return Err(describe(res).await);
    }
    res.json().await.map(Some).map_err(net)
}

/// For a `get_optional` that must find something.
pub fn found<T>(v: Option<T>) -> Result<T, String> {
    v.ok_or_else(|| "404 Not Found".to_string())
}

pub struct RepoInfo {
    pub default_branch: String,
    /// Whether the token's user may push; false without a user token.
    pub push: bool,
    /// Whether the token's user may close PRs: triage or more.
    pub triage: bool,
    /// "owner/name" of the repo it was forked from, if it's a fork.
    pub parent: Option<String>,
}

pub async fn repo_info(
    http: &reqwest::Client,
    api: &str,
    auth: Auth<'_>,
) -> Result<RepoInfo, String> {
    repo_info_of(http, api, repo(), auth).await.and_then(found)
}

/// Like `repo_info` for any repo; None when it doesn't exist or the token can't see it.
pub async fn repo_info_of(
    http: &reqwest::Client,
    api: &str,
    full_name: &str,
    auth: Auth<'_>,
) -> Result<Option<RepoInfo>, String> {
    #[derive(Deserialize)]
    struct Repo {
        default_branch: String,
        permissions: Option<Permissions>,
        parent: Option<Parent>,
    }
    #[derive(Deserialize)]
    struct Parent {
        full_name: String,
    }
    #[derive(Deserialize)]
    struct Permissions {
        #[serde(default)]
        admin: bool,
        #[serde(default)]
        maintain: bool,
        #[serde(default)]
        push: bool,
        #[serde(default)]
        triage: bool,
    }
    let Some(repo): Option<Repo> =
        get_optional(http, &format!("{api}/repos/{full_name}"), auth).await?
    else {
        return Ok(None);
    };
    let p = repo.permissions;
    Ok(Some(RepoInfo {
        default_branch: repo.default_branch,
        push: p.as_ref().is_some_and(|p| p.push),
        triage: p.is_some_and(|p| p.admin || p.maintain || p.push || p.triage),
        parent: repo.parent.map(|p| p.full_name),
    }))
}

/// A pull request as the REST API returns it.
#[derive(Debug, Deserialize)]
pub struct Pr {
    pub number: i32,
    pub title: String,
    pub html_url: String,
    /// Open or closed: REST reports merged PRs as closed.
    pub state: PrState,
    /// None for a deleted account.
    pub user: Option<User>,
    pub created_at: DateTime<Utc>,
    pub merged_at: Option<DateTime<Utc>>,
    pub head: Head,
    pub base: Base,
}

#[derive(Debug, Deserialize)]
pub struct User {
    pub login: String,
}

#[derive(Debug, Deserialize)]
pub struct Head {
    pub sha: String,
    #[serde(rename = "ref")]
    pub branch: String,
    /// None when the fork was deleted.
    pub repo: Option<Repo>,
}

#[derive(Debug, Deserialize)]
pub struct Base {
    pub repo: Repo,
}

#[derive(Debug, Deserialize)]
pub struct Repo {
    pub full_name: String,
}

impl Pr {
    /// GitHub shows deleted accounts as "ghost".
    pub fn author(&self) -> &str {
        self.user.as_ref().map_or("ghost", |u| &u.login)
    }

    /// Whether it merges into the TWIR repo.
    pub fn in_repo(&self) -> bool {
        self.base.repo.full_name.eq_ignore_ascii_case(repo())
    }
}

fn get(state: &AppState, url: &str) -> reqwest::RequestBuilder {
    request(&state.http, url, Auth::Public)
}

/// GET of public data, parsed as JSON.
pub async fn json<T: DeserializeOwned>(state: &AppState, url: &str) -> Result<T> {
    Ok(get(state, url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

/// None when unchanged since `etag`; otherwise the response and its new ETag.
pub async fn get_if_changed(
    state: &AppState,
    url: &str,
    etag: Option<&str>,
) -> Result<Option<(reqwest::Response, Option<String>)>> {
    let mut req = get(state, url);
    if let Some(etag) = etag {
        req = req.header("If-None-Match", etag);
    }
    let res = req.send().await?;
    if res.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(None);
    }
    let res = res.error_for_status()?;
    let etag = res
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    Ok(Some((res, etag)))
}

#[cfg(test)]
mod tests {
    use axum::{
        Json,
        http::StatusCode,
        response::{IntoResponse, Response},
    };
    use serde_json::json;

    use super::mock;
    use super::{Auth, TokenAnswer, blames_server_token, token_answer};

    async fn answer(respond: fn() -> Response) -> (TokenAnswer, Option<String>) {
        let (api, log) = mock::serve(move |_, _| respond()).await;
        let answer = token_answer(&reqwest::Client::new(), &api, "t0ken").await;
        let auth = log.lock().unwrap()[0].auth.clone();
        (answer, auth)
    }

    #[test]
    fn only_a_401_on_the_sent_server_token_rejects_it() {
        assert!(blames_server_token(Auth::Public, true));
        assert!(!blames_server_token(Auth::Public, false));
        assert!(!blames_server_token(Auth::User("u"), true));
    }

    #[tokio::test]
    async fn token_check_tells_rejection_from_rate_limit() {
        let (a, auth) = answer(|| Json(json!({ "full_name": "x" })).into_response()).await;
        assert_eq!(a, TokenAnswer::Accepted);
        assert_eq!(auth.as_deref(), Some("Bearer t0ken"));

        let (a, _) = answer(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "message": "Bad credentials" })),
            )
                .into_response()
        })
        .await;
        assert_eq!(
            a,
            TokenAnswer::Rejected("401 Unauthorized: Bad credentials".into())
        );

        // rust-lang's enterprise refuses tokens that live longer than a year.
        let (a, _) = answer(|| {
            (
                StatusCode::FORBIDDEN,
                Json(json!({ "message": "lifetime too long" })),
            )
                .into_response()
        })
        .await;
        assert_eq!(
            a,
            TokenAnswer::Rejected("403 Forbidden: lifetime too long".into())
        );

        let (a, _) = answer(|| {
            (
                StatusCode::FORBIDDEN,
                [("x-ratelimit-remaining", "0")],
                "rate limited",
            )
                .into_response()
        })
        .await;
        assert_eq!(a, TokenAnswer::Unknown);

        let (a, _) = answer(|| StatusCode::BAD_GATEWAY.into_response()).await;
        assert_eq!(a, TokenAnswer::Unknown);
    }
}
