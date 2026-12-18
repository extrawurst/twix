//! Close a community-link PR with a standard reply, posted as the editor. `close` only talks to
//! GitHub, never the DB, so tests run it against a mock.

use askama::Template;
use axum::{
    Form,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use axum_extra::extract::PrivateCookieJar;
use serde::Deserialize;

use crate::{
    AppError, AppState, auth,
    auth::CanEdit,
    db::{self, text_enum},
    github::app::CLOSE_PRS,
    github::{self, Auth, write},
    page,
    prs::write_job::{Claim, Done},
    store::{self, PrState},
};

const ACCEPTED: &str = include_str!("../../responses/accepted.md");
const NOT_ACCEPTED: &str = include_str!("../../responses/not-accepted.md");

text_enum! {
    /// The standard reply, as stored in `pr_closures.response` and sent by the form.
    pub enum Kind {
        Accepted => "accepted",
        NotAccepted => "not-accepted",
    }
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::NotAccepted => "not accepted",
        }
    }

    /// The comment exactly as posted; `{author}` is the only placeholder.
    pub fn render(self, author: &str) -> String {
        let text = match self {
            Self::Accepted => ACCEPTED,
            Self::NotAccepted => NOT_ACCEPTED,
        };
        text.trim().replace("{author}", &format!("@{author}"))
    }
}

/// What the editor confirmed, carried through the GitHub sign-in in the encrypted purpose cookie
/// as "close-pr:{number}:{kind}:{head sha}".
#[derive(Debug, PartialEq)]
pub struct Pending {
    pub number: i32,
    pub kind: Kind,
    pub head_sha: String,
}

impl Pending {
    pub fn purpose(&self) -> String {
        format!(
            "{}{}:{}:{}",
            auth::PURPOSE_CLOSE_PR,
            self.number,
            self.kind.as_str(),
            self.head_sha
        )
    }

    pub fn parse(purpose: &str) -> Option<Self> {
        let rest = purpose.strip_prefix(auth::PURPOSE_CLOSE_PR)?;
        let mut parts = rest.split(':');
        let (Some(number), Some(kind), Some(sha), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        Some(Self {
            number: number.parse().ok().filter(|n| *n > 0)?,
            kind: Kind::parse(kind)?,
            head_sha: Some(sha).filter(|s| is_sha(s))?.to_string(),
        })
    }
}

fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

// ---------- GitHub ----------

pub async fn fetch_pr(
    http: &reqwest::Client,
    api: &str,
    auth: Auth<'_>,
    number: i32,
) -> Result<github::Pr, String> {
    let url = format!("{api}/repos/{}/pulls/{number}", github::repo());
    let pr: github::Pr = github::get_json(http, &url, auth).await?;
    if pr.number != number {
        return Err(format!("GitHub returned PR #{} instead", pr.number));
    }
    Ok(pr)
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Closed {
        comment_url: String,
    },
    /// Closed or merged before we got to it; nothing was written.
    AlreadyClosed,
}

/// Why nothing (or, for `CloseFailed`, only the comment) was written.
#[derive(Debug, PartialEq)]
pub enum Refused {
    Lookup(String),
    OtherRepo(String),
    Changed,
    /// The editor's own GitHub account can't close PRs on the repo.
    NoAccess,
    CommentFailed(String),
    CloseFailed {
        comment_url: String,
        error: String,
    },
}

/// The URL of this reply if `login` already posted it on the PR, e.g. before a failed close.
/// The other standard reply doesn't count: closing as accepted must not point at a rejection.
async fn earlier_reply(
    http: &reqwest::Client,
    api: &str,
    token: &str,
    number: i32,
    login: &str,
    reply: &str,
) -> Result<Option<String>, String> {
    #[derive(Deserialize)]
    struct Comment {
        html_url: String,
        body: Option<String>,
        user: Option<github::User>,
    }
    let url = format!(
        "{api}/repos/{}/issues/{number}/comments?per_page=100",
        github::repo()
    );
    let comments: Vec<Comment> = github::get_json(http, &url, Auth::User(token)).await?;
    Ok(comments
        .into_iter()
        .find(|c| {
            c.user
                .as_ref()
                .is_some_and(|u| u.login.eq_ignore_ascii_case(login))
                && c.body.as_deref().is_some_and(|b| b.trim() == reply.trim())
        })
        .map(|c| c.html_url))
}

/// Re-checks the PR, comments, and only closes it if the comment worked. Reuses the same reply
/// if the editor already posted it, so a retry after a failed close doesn't comment twice.
pub async fn close(
    http: &reqwest::Client,
    api: &str,
    token: &str,
    login: &str,
    number: i32,
    kind: Kind,
    head_sha: &str,
) -> Result<Outcome, Refused> {
    let pr = fetch_pr(http, api, Auth::User(token), number)
        .await
        .map_err(Refused::Lookup)?;
    if !pr.in_repo() {
        return Err(Refused::OtherRepo(pr.base.repo.full_name));
    }
    if pr.state != PrState::Open {
        return Ok(Outcome::AlreadyClosed);
    }
    if pr.head.sha != head_sha {
        return Err(Refused::Changed);
    }
    // Otherwise the comment would promise a close that then fails.
    let repo = github::repo_info(http, api, Auth::User(token))
        .await
        .map_err(Refused::Lookup)?;
    if !repo.triage {
        return Err(Refused::NoAccess);
    }

    let gh = write::Writer {
        http,
        api,
        repo: github::repo(),
        token,
    };
    let text = kind.render(pr.author());
    let earlier = earlier_reply(http, api, token, number, login, &text)
        .await
        .map_err(Refused::Lookup)?;
    let comment_url = match earlier {
        Some(url) => url,
        None => gh
            .comment(number, &text)
            .await
            .map_err(Refused::CommentFailed)?
            .unwrap_or_else(|| pr.html_url.clone()),
    };

    match gh.close_pr(number).await {
        Ok(()) => Ok(Outcome::Closed { comment_url }),
        Err(error) => Err(Refused::CloseFailed { comment_url, error }),
    }
}

// ---------- pages ----------

struct Choice {
    kind: Kind,
    body: String,
    checked: bool,
}

struct Confirm {
    head_sha: String,
    short_sha: String,
    choices: Vec<Choice>,
}

#[derive(Template)]
#[template(path = "close_pr.html")]
struct ConfirmPage {
    me: db::User,
    number: i32,
    title: String,
    author: String,
    links: Vec<store::OpenPrLink>,
    last: Option<store::PrClosure>,
    /// Why there's no form, e.g. already closed.
    blocked: Option<String>,
    /// The form; None when the PR can't be closed from here.
    confirm: Option<Confirm>,
}

fn done(
    me: &db::User,
    number: i32,
    tone: &'static str,
    message: String,
    comment_url: Option<String>,
) -> Response {
    let pr_url = format!("https://github.com/{}/pull/{number}", github::repo());
    let mut links = vec![(pr_url, format!("PR #{number} on GitHub"))];
    links.extend(comment_url.map(|url| (url, "the comment".to_string())));
    page(Done {
        me: me.clone(),
        heading: format!("PR #{number}"),
        tone,
        message,
        links,
        back: "/community#open-prs",
    })
}

pub async fn confirm(
    State(state): State<AppState>,
    CanEdit(me): CanEdit,
    Path(number): Path<i32>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let links: Vec<_> = store::open_pr_links(&mut conn, me.id)
        .await?
        .into_iter()
        .filter(|l| l.pr_number == number)
        .collect();
    let last = store::pr_closures(&mut conn, chrono::DateTime::UNIX_EPOCH, Some(number))
        .await?
        .into_iter()
        .next();
    let app_can_close = github::app::last_check_allows(&mut conn, &CLOSE_PRS).await?;
    let is_section = store::is_section_pr(&mut conn, number).await?;
    drop(conn);

    let mut p = ConfirmPage {
        title: links.first().map_or_default(|l| l.pr_title.clone()),
        author: links.first().map_or_default(|l| l.pr_author.clone()),
        me,
        number,
        links,
        last,
        blocked: None,
        confirm: None,
    };
    if is_section {
        p.blocked = Some(format!(
            "PR #{number} is the community section PR, so it isn't closed from here."
        ));
        return Ok(page(p));
    }
    if p.links.is_empty() {
        p.blocked = Some(format!(
            "PR #{number} isn't an open community-link PR here, so there's nothing to close."
        ));
        return Ok(page(p));
    }
    if !app_can_close {
        p.blocked = Some(NO_APP.into());
        return Ok(page(p));
    }
    // Read-only, so the server token will do; the editor's token comes after confirming.
    let pr = match fetch_pr(&state.http, github::API, Auth::Public, number).await {
        Ok(pr) => pr,
        Err(e) => {
            p.blocked = Some(format!("Couldn't load PR #{number} from GitHub ({e})."));
            return Ok(page(p));
        }
    };
    p.title.clone_from(&pr.title);
    p.author = pr.author().to_string();
    if !pr.in_repo() {
        p.blocked = Some(format!("PR #{number} isn't in {}.", github::repo()));
    } else if pr.state != PrState::Open {
        p.blocked = Some(format!(
            "PR #{number} is already closed on GitHub. It leaves this list with the next sync."
        ));
    } else {
        let denied = p.links.iter().any(|l| l.denied_by.is_some());
        let preselected = if denied {
            Kind::NotAccepted
        } else {
            Kind::Accepted
        };
        p.confirm = Some(Confirm {
            choices: Kind::ALL
                .iter()
                .map(|&kind| Choice {
                    kind,
                    body: kind.render(pr.author()),
                    checked: kind == preselected,
                })
                .collect(),
            short_sha: pr.head.sha.chars().take(7).collect(),
            head_sha: pr.head.sha,
        });
    }
    Ok(page(p))
}

#[derive(Deserialize)]
pub struct CloseForm {
    response: Kind,
    sha: String,
}

const NO_APP: &str = "The twix GitHub App isn't installed on the repo with permission to write to \
                      pull requests, so PRs can't be closed from here. Nothing was posted. The \
                      home page shows what's missing.";

/// Sends the editor through a fresh GitHub sign-in; `finish` runs when they come back.
pub async fn start(
    State(state): State<AppState>,
    CanEdit(me): CanEdit,
    Path(number): Path<i32>,
    jar: PrivateCookieJar,
    Form(form): Form<CloseForm>,
) -> Result<Response, AppError> {
    if state.config.dev_login.is_some() {
        let msg = format!(
            "Dev login has no GitHub token, so PRs can't be closed from here. Nothing was \
             posted and PR #{number} is unchanged."
        );
        return Ok((
            StatusCode::BAD_REQUEST,
            done(&me, number, "warn", msg, None),
        )
            .into_response());
    }
    if !is_sha(&form.sha) {
        return Ok((StatusCode::BAD_REQUEST, "Reload the page and try again.").into_response());
    }
    let mut conn = state.pool.get().await?;
    if !github::app::last_check_allows(&mut conn, &CLOSE_PRS).await? {
        return Ok((
            StatusCode::CONFLICT,
            done(&me, number, "warn", NO_APP.into(), None),
        )
            .into_response());
    }
    let kind = form.response;
    let pending = Pending {
        number,
        kind,
        head_sha: form.sha,
    };
    tracing::info!(by = %me.github_login, pr = number, response = kind.as_str(), "PR close requested");
    auth::authorize(&state, jar, Some(&pending.purpose()))
}

/// Runs from the sign-in callback with the editor's fresh token.
pub async fn finish(
    state: &AppState,
    editor: &db::User,
    token: &str,
    pending: Pending,
) -> Result<Response, AppError> {
    let Pending {
        number,
        kind,
        head_sha,
    } = pending;
    if !editor.can_edit() {
        return Ok((StatusCode::FORBIDDEN, "Readers can't change anything.").into_response());
    }
    let Some(claim) = Claim::take(format!("close-pr:{number}")) else {
        let msg = format!("PR #{number} is already being closed. Nothing more was posted.");
        return Ok(done(editor, number, "warn", msg, None));
    };
    // Only PRs we list as community-link PRs, whatever the cookie says.
    let mut conn = state.pool.get().await?;
    if !store::pr_is_known(&mut conn, number).await?
        || store::is_section_pr(&mut conn, number).await?
    {
        let msg = format!("PR #{number} isn't a community-link PR here. Nothing was posted.");
        return Ok(done(editor, number, "error", msg, None));
    }
    drop(conn);

    let http = write::client()?;
    // Detached, so a client disconnect can't drop it between closing and recording.
    let task = tokio::spawn({
        let (state, token) = (state.clone(), token.to_string());
        let (login, editor_id) = (editor.github_login.clone(), editor.id);
        async move {
            let _claim = claim;
            let result = close(&http, github::API, &token, &login, number, kind, &head_sha).await;
            let (recorded, to_draft) = match &result {
                Ok(Outcome::Closed { comment_url }) => {
                    tracing::info!(by = %login, pr = number, response = kind.as_str(), "PR closed");
                    // Closed on GitHub either way, so a database failure must not hide that.
                    let recorded = async {
                        let mut conn = state.pool.get().await?;
                        store::record_pr_closure(&mut conn, number, editor_id, kind, comment_url)
                            .await
                    }
                    .await;
                    if let Err(e) = &recorded {
                        tracing::error!(error = ?e, pr = number, "PR closed but not recorded");
                    }
                    // The accepted reply promises the links are in the upcoming issue.
                    let to_draft = if recorded.is_ok() && kind == Kind::Accepted {
                        let added = async {
                            let mut conn = state.pool.get().await?;
                            store::add_closed_pr_links(&mut conn, number, editor_id).await
                        }
                        .await;
                        Some(match added {
                            Ok(Some(l)) => ToDraft::Added(l.added, l.elsewhere),
                            Ok(None) => ToDraft::NoDraft,
                            Err(e) => {
                                tracing::error!(error = ?e, pr = number, "accepted PR's links not added");
                                ToDraft::Failed
                            }
                        })
                    } else {
                        None
                    };
                    (recorded.is_ok(), to_draft)
                }
                _ => (false, None),
            };
            (result, recorded, to_draft)
        }
    });
    let (result, recorded, to_draft) = task.await?;
    let nothing = "Nothing was posted and the PR is unchanged.";
    let (tone, message, comment_url) = match result {
        Ok(Outcome::Closed { comment_url }) if recorded => (
            match to_draft {
                Some(ToDraft::NoDraft | ToDraft::Failed) => "warn",
                _ => "ok",
            },
            closed_message(number, kind, to_draft),
            Some(comment_url),
        ),
        Ok(Outcome::Closed { comment_url }) => (
            "warn",
            format!(
                "PR #{number} is closed with your comment, but recording it here failed. It \
                 leaves the list with the next sync."
            ),
            Some(comment_url),
        ),
        Ok(Outcome::AlreadyClosed) => (
            "ok",
            format!("PR #{number} was already closed, so nothing was posted."),
            None,
        ),
        Err(Refused::Changed) => (
            "warn",
            format!(
                "PR #{number} changed since you reviewed it. {nothing} Have another look and try again."
            ),
            None,
        ),
        Err(Refused::OtherRepo(repo)) => (
            "error",
            format!(
                "PR #{number} is in {repo}, not {}. {nothing}",
                github::repo()
            ),
            None,
        ),
        Err(Refused::NoAccess) => (
            "error",
            format!(
                "Your GitHub account can't close PRs on {} (that takes triage or write access). \
                 {nothing}",
                github::repo()
            ),
            None,
        ),
        Err(Refused::Lookup(e)) => (
            "error",
            format!("Couldn't load PR #{number} from GitHub ({e}). {nothing}"),
            None,
        ),
        Err(Refused::CommentFailed(e)) => {
            tracing::warn!(by = %editor.github_login, pr = number, error = %e, "PR comment failed");
            (
                "error",
                format!(
                    "Posting the comment failed ({e}), so PR #{number} was left open. Check the \
                     PR on GitHub before trying again."
                ),
                None,
            )
        }
        Err(Refused::CloseFailed { comment_url, error }) => {
            tracing::warn!(by = %editor.github_login, pr = number, %error, "PR commented but not closed");
            (
                "error",
                format!(
                    "Your comment is posted, but closing PR #{number} failed ({error}). Close it \
                     by hand on GitHub, or try again here: a retry with the same reply reuses your comment."
                ),
                Some(comment_url),
            )
        }
    };
    Ok(done(editor, number, tone, message, comment_url))
}

/// What closing as accepted did with the PR's links.
#[derive(Clone, Copy)]
enum ToDraft {
    /// New items, and links already in another issue; links already in the draft aren't counted.
    Added(usize, usize),
    NoDraft,
    Failed,
}

fn links_were(n: usize) -> String {
    format!("{n} {}", if n == 1 { "link was" } else { "links were" })
}

/// `to_draft` is None unless the PR was closed as accepted.
fn closed_message(number: i32, kind: Kind, to_draft: Option<ToDraft>) -> String {
    let closed = format!(
        "Posted the {} response and closed PR #{number}.",
        kind.label()
    );
    match to_draft {
        None => closed,
        Some(ToDraft::Added(0, elsewhere)) if elsewhere > 0 => {
            format!("{closed} {} already in an issue.", links_were(elsewhere))
        }
        Some(ToDraft::Added(n, elsewhere)) => {
            let s = if n == 1 { "" } else { "s" };
            let mut msg = format!("{closed} Added {n} new link{s} to the draft, with their votes.");
            if elsewhere > 0 {
                msg += &format!(" {} already in an issue.", links_were(elsewhere));
            }
            msg
        }
        Some(ToDraft::NoDraft) => format!(
            "{closed} There's no draft issue yet, so its links weren't added: submit any that \
             aren't in an issue yet once there is one."
        ),
        Some(ToDraft::Failed) => {
            format!("{closed} Adding its links to the draft failed, so submit them by hand.")
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        Json,
        http::{Method, StatusCode},
        response::{IntoResponse, Response},
    };
    use serde_json::{Value, json};

    use super::*;
    use crate::github::mock::{Request, not_found, writes};

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const TOKEN: &str = "user-token";
    const REPO_PATH: &str = "/repos/rust-lang/this-week-in-rust";
    const PR_PATH: &str = "/repos/rust-lang/this-week-in-rust/pulls/42";
    const COMMENTS_PATH: &str = "/repos/rust-lang/this-week-in-rust/issues/42/comments";

    struct Mock {
        state: &'static str,
        repo: &'static str,
        sha: &'static str,
        comment_status: StatusCode,
        /// The comment posts, but GitHub's answer isn't the expected JSON.
        garbled_comment: bool,
        close_status: StatusCode,
        /// A standard reply already on the PR, by this login.
        replied_by: Option<&'static str>,
        replied_with: Kind,
        /// The editor's `permissions` on the repo.
        permissions: Value,
    }

    impl Default for Mock {
        fn default() -> Self {
            Self {
                state: "open",
                repo: "rust-lang/this-week-in-rust",
                sha: SHA,
                comment_status: StatusCode::CREATED,
                garbled_comment: false,
                close_status: StatusCode::OK,
                replied_by: None,
                replied_with: Kind::Accepted,
                permissions: json!({ "admin": false, "maintain": false, "push": false, "triage": true, "pull": true }),
            }
        }
    }

    /// GitHub as far as PR #42 goes.
    fn respond(mock: &Mock, r: &Request) -> Response {
        match (&r.method, r.path.as_str()) {
            (&Method::GET, REPO_PATH) => Json(json!({
                "full_name": "rust-lang/this-week-in-rust",
                "default_branch": "main",
                "permissions": mock.permissions,
            }))
            .into_response(),
            (&Method::GET, PR_PATH) => {
                let mut pr = github::mock::pr(42);
                pr["state"] = json!(mock.state);
                pr["head"]["sha"] = json!(mock.sha);
                pr["base"]["repo"]["full_name"] = json!(mock.repo);
                Json(pr).into_response()
            }
            (&Method::GET, COMMENTS_PATH) => {
                let mut comments = vec![json!({
                    "html_url": "https://github.com/x#c-0",
                    "body": "Nice post!",
                    "user": { "login": "editor" },
                })];
                if let Some(login) = mock.replied_by {
                    comments.push(json!({
                        "html_url": "https://github.com/rust-lang/this-week-in-rust/pull/42#issuecomment-0",
                        "body": format!("{}\n", mock.replied_with.render("alice")),
                        "user": { "login": login },
                    }));
                }
                Json(comments).into_response()
            }
            (&Method::POST, COMMENTS_PATH) if mock.garbled_comment => {
                (StatusCode::CREATED, "not json").into_response()
            }
            (&Method::POST, COMMENTS_PATH) => (
                mock.comment_status,
                Json(json!({
                    "html_url": "https://github.com/rust-lang/this-week-in-rust/pull/42#issuecomment-1",
                    "message": "boom",
                })),
            )
                .into_response(),
            (&Method::PATCH, PR_PATH) => (
                mock.close_status,
                Json(json!({ "state": "closed", "message": "Resource not accessible by integration" })),
            )
                .into_response(),
            _ => not_found(),
        }
    }

    async fn run(mock: Mock, number: i32) -> (Result<Outcome, Refused>, Vec<Request>) {
        let (api, log) = github::mock::serve(move |r, _| respond(&mock, r)).await;
        let http = reqwest::Client::new();
        let result = close(&http, &api, TOKEN, "editor", number, Kind::Accepted, SHA).await;
        let log = log.lock().unwrap().clone();
        // Whatever happened, only the requested PR was addressed, always with the editor's token.
        let allowed = [
            REPO_PATH.to_string(),
            format!("/repos/rust-lang/this-week-in-rust/pulls/{number}"),
            format!("/repos/rust-lang/this-week-in-rust/issues/{number}/comments"),
        ];
        for r in &log {
            assert!(allowed.contains(&r.path), "unexpected request {r:?}");
            assert_eq!(r.auth.as_deref(), Some("Bearer user-token"));
        }
        (result, log)
    }

    #[tokio::test]
    async fn comments_once_then_closes_once() {
        let (result, log) = run(Mock::default(), 42).await;
        assert_eq!(
            result,
            Ok(Outcome::Closed {
                comment_url:
                    "https://github.com/rust-lang/this-week-in-rust/pull/42#issuecomment-1".into()
            })
        );
        let w = writes(&log);
        assert_eq!(w.len(), 2, "{log:?}");
        assert_eq!(
            (&w[0].method, w[0].path.as_str()),
            (&Method::POST, COMMENTS_PATH)
        );
        assert_eq!(
            w[0].body,
            Some(json!({ "body": Kind::Accepted.render("alice") }))
        );
        assert_eq!(
            (&w[1].method, w[1].path.as_str()),
            (&Method::PATCH, PR_PATH)
        );
        assert_eq!(w[1].body, Some(json!({ "state": "closed" })));
        // The re-fetch, the editor's access and the check for an earlier reply came first.
        assert_eq!(
            (&log[0].method, log[0].path.as_str()),
            (&Method::GET, PR_PATH)
        );
        assert_eq!(
            (&log[1].method, log[1].path.as_str()),
            (&Method::GET, REPO_PATH)
        );
        assert_eq!(
            (&log[2].method, log[2].path.as_str()),
            (&Method::GET, COMMENTS_PATH)
        );
        assert_eq!(log.len(), 5);
    }

    #[tokio::test]
    async fn retry_reuses_the_editors_earlier_reply() {
        let mock = Mock {
            replied_by: Some("Editor"),
            ..Default::default()
        };
        let (result, log) = run(mock, 42).await;
        assert_eq!(
            result,
            Ok(Outcome::Closed {
                comment_url:
                    "https://github.com/rust-lang/this-week-in-rust/pull/42#issuecomment-0".into()
            })
        );
        let w = writes(&log);
        assert_eq!(w.len(), 1, "{log:?}");
        assert_eq!(
            (&w[0].method, w[0].path.as_str()),
            (&Method::PATCH, PR_PATH)
        );
    }

    #[tokio::test]
    async fn the_other_reply_doesnt_count() {
        let mock = Mock {
            replied_by: Some("editor"),
            replied_with: Kind::NotAccepted,
            ..Default::default()
        };
        let (_, log) = run(mock, 42).await;
        let w = writes(&log);
        assert_eq!(w.len(), 2, "{log:?}");
        assert_eq!(
            w[0].body,
            Some(json!({ "body": Kind::Accepted.render("alice") }))
        );
    }

    #[tokio::test]
    async fn someone_elses_reply_doesnt_count() {
        let mock = Mock {
            replied_by: Some("other-editor"),
            ..Default::default()
        };
        let (_, log) = run(mock, 42).await;
        let w = writes(&log);
        assert_eq!(w.len(), 2, "{log:?}");
        assert_eq!(w[0].method, Method::POST);
    }

    #[tokio::test]
    async fn closed_pr_gets_no_writes() {
        let mock = Mock {
            state: "closed",
            ..Default::default()
        };
        let (result, log) = run(mock, 42).await;
        assert_eq!(result, Ok(Outcome::AlreadyClosed));
        assert!(writes(&log).is_empty(), "{log:?}");
    }

    #[tokio::test]
    async fn pr_in_another_repo_gets_no_writes() {
        let mock = Mock {
            repo: "someone/this-week-in-rust",
            ..Default::default()
        };
        let (result, log) = run(mock, 42).await;
        assert_eq!(
            result,
            Err(Refused::OtherRepo("someone/this-week-in-rust".into()))
        );
        assert!(writes(&log).is_empty(), "{log:?}");
    }

    #[tokio::test]
    async fn changed_head_gets_no_writes() {
        let mock = Mock {
            sha: "fedcba9876543210fedcba9876543210fedcba98",
            ..Default::default()
        };
        let (result, log) = run(mock, 42).await;
        assert_eq!(result, Err(Refused::Changed));
        assert!(writes(&log).is_empty(), "{log:?}");
    }

    #[tokio::test]
    async fn failed_comment_means_no_close() {
        let mock = Mock {
            comment_status: StatusCode::INTERNAL_SERVER_ERROR,
            ..Default::default()
        };
        let (result, log) = run(mock, 42).await;
        assert!(
            matches!(result, Err(Refused::CommentFailed(_))),
            "{result:?}"
        );
        let w = writes(&log);
        assert_eq!(w.len(), 1, "{log:?}");
        assert_eq!(w[0].method, Method::POST);
    }

    #[tokio::test]
    async fn garbled_comment_answer_still_closes_and_links_the_pr() {
        let mock = Mock {
            garbled_comment: true,
            ..Default::default()
        };
        let (result, log) = run(mock, 42).await;
        let pr_url = github::mock::pr(42)["html_url"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            result,
            Ok(Outcome::Closed {
                comment_url: pr_url
            })
        );
        assert_eq!(writes(&log).len(), 2);
    }

    #[tokio::test]
    async fn failed_close_after_comment_is_reported() {
        let mock = Mock {
            close_status: StatusCode::FORBIDDEN,
            ..Default::default()
        };
        let (result, log) = run(mock, 42).await;
        assert_eq!(
            result,
            Err(Refused::CloseFailed {
                comment_url:
                    "https://github.com/rust-lang/this-week-in-rust/pull/42#issuecomment-1".into(),
                error: "403 Forbidden: Resource not accessible by integration".into(),
            })
        );
        assert_eq!(writes(&log).len(), 2);
    }

    #[tokio::test]
    async fn editor_without_triage_gets_no_writes() {
        for permissions in [
            json!({ "admin": false, "maintain": false, "push": false, "triage": false, "pull": true }),
            // No permissions at all, e.g. a token that can't see them.
            Value::Null,
        ] {
            let mock = Mock {
                permissions,
                ..Default::default()
            };
            let (result, log) = run(mock, 42).await;
            assert_eq!(result, Err(Refused::NoAccess));
            assert!(writes(&log).is_empty(), "{log:?}");
        }
    }

    #[tokio::test]
    async fn push_access_is_enough() {
        let mock = Mock {
            permissions: json!({ "push": true, "triage": false }),
            ..Default::default()
        };
        let (result, _) = run(mock, 42).await;
        assert!(matches!(result, Ok(Outcome::Closed { .. })), "{result:?}");
    }

    #[test]
    fn accepted_close_says_where_the_links_went() {
        let msg = |to_draft| closed_message(42, Kind::Accepted, Some(to_draft));
        assert!(msg(ToDraft::Added(2, 0)).contains("Added 2 new links to the draft"));
        assert!(msg(ToDraft::Added(1, 0)).contains("Added 1 new link to the draft"));
        assert!(msg(ToDraft::Added(1, 2)).ends_with("2 links were already in an issue."));
        let all_published = msg(ToDraft::Added(0, 1));
        assert!(all_published.ends_with("1 link was already in an issue."));
        assert!(!all_published.contains("Added"));
        assert!(msg(ToDraft::NoDraft).contains("no draft issue yet"));
        assert!(msg(ToDraft::Failed).contains("by hand"));
        assert!(!closed_message(42, Kind::NotAccepted, None).contains("draft"));
    }

    #[tokio::test]
    async fn unknown_pr_gets_no_writes() {
        let (result, log) = run(Mock::default(), 43).await;
        assert!(matches!(result, Err(Refused::Lookup(_))), "{result:?}");
        assert_eq!(log.len(), 1);
        assert_eq!(
            (&log[0].method, log[0].path.as_str()),
            (&Method::GET, "/repos/rust-lang/this-week-in-rust/pulls/43")
        );
    }

    #[test]
    fn renders_author_as_mention() {
        for kind in Kind::ALL {
            let body = kind.render("alice");
            assert!(body.contains("@alice"), "{body}");
            assert!(!body.contains('{') && !body.contains('}'), "{body}");
        }
    }

    /// Posted as the editor, so they must never name twix. `{author}` is the only placeholder.
    #[test]
    fn responses_are_safe_to_post() {
        for (file, text) in [("accepted.md", ACCEPTED), ("not-accepted.md", NOT_ACCEPTED)] {
            assert!(
                !text.to_lowercase().contains("twix"),
                "responses/{file} mentions twix"
            );
            let mut rest = text;
            while let Some(start) = rest.find('{') {
                let end = rest[start..]
                    .find('}')
                    .unwrap_or_else(|| panic!("responses/{file}: unclosed '{{'"));
                let placeholder = &rest[start..=(start + end)];
                assert_eq!(
                    placeholder, "{author}",
                    "responses/{file}: unknown placeholder"
                );
                rest = &rest[start + end + 1..];
            }
            assert!(!rest.contains('}'), "responses/{file}: stray '}}'");
        }
    }

    #[test]
    fn purpose_round_trips_and_rejects_garbage() {
        let p = Pending {
            number: 42,
            kind: Kind::NotAccepted,
            head_sha: SHA.into(),
        };
        assert_eq!(Pending::parse(&p.purpose()), Some(p));
        for bad in [
            "pr-scan",
            "close-pr:42:accepted",
            "close-pr:42:maybe:0123456789abcdef0123456789abcdef01234567",
            "close-pr:-1:accepted:0123456789abcdef0123456789abcdef01234567",
            "close-pr:42:accepted:not-a-sha",
            "close-pr:42:accepted:0123456789abcdef0123456789abcdef01234567:x",
        ] {
            assert_eq!(Pending::parse(bad), None, "{bad}");
        }
    }
}
