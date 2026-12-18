use askama::Template;
use axum::{
    extract::{FromRef, FromRequestParts, Query, State},
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Redirect, Response},
};
use axum_extra::extract::{
    PrivateCookieJar,
    cookie::{Cookie, SameSite},
};
use serde::Deserialize;

use crate::{
    AppError, AppState, db,
    github::{self, Auth},
    page,
};

const SESSION_COOKIE: &str = "twix_session";
/// Sessions end after this, so a leaked cookie doesn't work forever.
const SESSION_MAX_AGE_SECS: i64 = 30 * 24 * 60 * 60;
const STATE_COOKIE: &str = "twix_oauth_state";
/// Set when the sign-in round trip exists to hand a fresh token to a background job.
const PURPOSE_COOKIE: &str = "twix_oauth_purpose";
pub const PURPOSE_PR_SCAN: &str = "pr-scan";
pub const PURPOSE_APP_CHECK: &str = "app-check";
/// Prefix; the rest says which PR, response and head commit (see close_pr::Pending).
pub const PURPOSE_CLOSE_PR: &str = "close-pr:";
/// Prefix; the rest says which issue and which preview (see section_pr::Pending).
pub const PURPOSE_SECTION_PR: &str = "section-pr:";

/// The cookie holds "{user id}.{issued at}", encrypted.
fn session_value(user_id: i32) -> String {
    format!("{user_id}.{}", chrono::Utc::now().timestamp())
}

/// Drops the session cookie, matching the path `cookie` sets.
fn end_session(jar: PrivateCookieJar) -> PrivateCookieJar {
    jar.remove(Cookie::build(SESSION_COOKIE).path("/"))
}

/// The session's user id and issue time, if the cookie is there and not expired.
fn session(jar: &PrivateCookieJar) -> Option<db::Session> {
    let cookie = jar.get(SESSION_COOKIE)?;
    let (id, issued) = cookie.value().split_once('.')?;
    let issued = issued.parse::<i64>().ok()?;
    let age = chrono::Utc::now().timestamp() - issued;
    if !(0..SESSION_MAX_AGE_SECS).contains(&age) {
        return None;
    }
    Some(db::Session {
        user_id: id.parse().ok()?,
        issued: chrono::DateTime::from_timestamp(issued, 0)?,
    })
}

fn cookie(state: &AppState, name: &'static str, value: String) -> Cookie<'static> {
    Cookie::build((name, value))
        .path("/")
        .http_only(true)
        .secure(state.config.secure_cookies())
        // Lax, not Strict: the cookie must survive GitHub's top-level redirect back to us.
        .same_site(SameSite::Lax)
        .build()
}

#[derive(Template)]
#[template(path = "landing.html")]
struct LandingPage {
    me: Option<db::User>,
    /// Signed-in visitors only: the last GitHub App check, None before the first one.
    app: Option<github::app::Diagnosis>,
    checked_ago: String,
    /// Per feature: None until checked, else what's missing.
    features: Vec<(&'static github::app::Feature, Option<Vec<String>>)>,
    /// The signed-in editor's fork, which the section PR uses until the app is on the TWIR repo.
    fork: Option<github::app::ForkCheck>,
    check_failed: bool,
    /// Checked in the last few minutes, e.g. at this sign-in: no need to offer "Check now".
    fresh: bool,
}

impl LandingPage {
    fn fork_ok(&self) -> bool {
        self.fork.as_ref().is_some_and(|f| f.missing.is_empty())
    }
}

#[derive(Deserialize)]
pub struct LandingQuery {
    check: Option<String>,
}

#[derive(Template)]
#[template(path = "forbidden.html")]
struct ForbiddenPage {
    login: String,
}

/// Public landing page, where sign-ins end up. Anonymous visits skip the DB so they don't wake Neon.
pub async fn login_page(
    State(state): State<AppState>,
    jar: PrivateCookieJar,
    Query(q): Query<LandingQuery>,
) -> Response {
    let looked_up = match session(&jar) {
        Some(s) => match state.pool.get().await {
            Ok(mut conn) => db::session_user(&mut conn, &s).await.ok(),
            Err(_) => None,
        },
        None => None,
    };
    // A session ended elsewhere: drop its cookie, or every visit would look it up again.
    let jar = if matches!(looked_up, Some(None)) {
        end_session(jar)
    } else {
        jar
    };
    let me = looked_up.flatten();
    let (mut app, mut fork, mut fork_needed) = (None, None, false);
    if let Some(me) = &me
        && let Ok(mut conn) = state.pool.get().await
    {
        app = github::app::load(&mut conn).await.ok().flatten();
        let upstream = app
            .as_ref()
            .is_some_and(|d| d.allows(&github::app::OPEN_SECTION_PR));
        if me.can_edit() && !upstream {
            fork_needed = true;
            fork = github::app::load_fork(&mut conn, &me.github_login)
                .await
                .ok()
                .flatten();
        }
    }
    let checked_ago = app
        .as_ref()
        .map_or_default(|d| crate::pages::items::ago(chrono::Utc::now() - d.checked_at));
    // A fork that couldn't be looked at keeps "Check now" on offer: the preview points here.
    let fresh = app
        .as_ref()
        .is_some_and(|d| chrono::Utc::now() - d.checked_at < chrono::TimeDelta::minutes(5))
        && (fork.is_some() || !fork_needed);
    let features = github::app::FEATURES
        .iter()
        .map(|f| (f, app.as_ref().map(|d| d.missing(f.needs))))
        .collect();
    let page = page(LandingPage {
        me,
        app,
        checked_ago,
        features,
        fork,
        fresh,
        check_failed: q.check.as_deref() == Some("failed"),
    });
    (jar, page).into_response()
}

pub async fn start(
    State(state): State<AppState>,
    jar: PrivateCookieJar,
) -> Result<Response, AppError> {
    if let Some(login) = &state.config.dev_login {
        let Some(user) = db::dev_user(&state.pool, login).await? else {
            return Ok((StatusCode::FORBIDDEN, "This user is deactivated.").into_response());
        };
        let jar = jar.add(cookie(&state, SESSION_COOKIE, session_value(user.id)));
        return Ok((jar, Redirect::to("/")).into_response());
    }
    authorize(&state, jar, None)
}

/// Redirects to GitHub's authorize page; `purpose` marks what the returned token is for.
pub fn authorize(
    state: &AppState,
    jar: PrivateCookieJar,
    purpose: Option<&str>,
) -> Result<Response, AppError> {
    if state.config.dev_login.is_some() {
        return Ok((
            StatusCode::BAD_REQUEST,
            "This needs a real GitHub sign-in, and dev login has no token. For the PR scan, use \
             `just scan-prs`.",
        )
            .into_response());
    }
    let csrf: String = rand::random::<[u8; 32]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let url = url::Url::parse_with_params(
        "https://github.com/login/oauth/authorize",
        [
            ("client_id", state.config.github_client_id.as_str()),
            ("redirect_uri", state.config.github_redirect_url.as_str()),
            ("state", csrf.as_str()),
        ],
    )?;
    let jar = jar.add(cookie(state, STATE_COOKIE, csrf));
    let jar = match purpose {
        Some(p) => jar.add(cookie(state, PURPOSE_COOKIE, p.to_string())),
        None => jar.remove(Cookie::build(PURPOSE_COOKIE).path("/")),
    };
    Ok((jar, Redirect::to(url.as_str())).into_response())
}

#[derive(Deserialize)]
pub struct Callback {
    code: Option<String>,
    state: Option<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    error_description: Option<String>,
}

#[derive(Deserialize)]
struct GithubUser {
    id: i64,
    login: String,
}

pub async fn callback(
    State(state): State<AppState>,
    jar: PrivateCookieJar,
    Query(q): Query<Callback>,
) -> Result<Response, AppError> {
    let expected = jar.get(STATE_COOKIE).map(|c| c.value().to_owned());
    let purpose = jar.get(PURPOSE_COOKIE).map(|c| c.value().to_owned());
    let jar = jar
        .remove(Cookie::build(STATE_COOKIE).path("/"))
        .remove(Cookie::build(PURPOSE_COOKIE).path("/"));
    let (Some(code), Some(got), Some(expected)) = (q.code, q.state, expected) else {
        return Ok((jar, Redirect::to("/login")).into_response());
    };
    if got != expected {
        return Ok((
            StatusCode::BAD_REQUEST,
            jar,
            "OAuth state mismatch. Please sign in again.",
        )
            .into_response());
    }

    // Never stored: it identifies the user, serves this one sign-in's purpose and is dropped.
    let token: TokenResponse = state
        .http
        .post("https://github.com/login/oauth/access_token")
        .header("Accept", "application/json")
        .form(&[
            ("client_id", state.config.github_client_id.as_str()),
            ("client_secret", state.config.github_client_secret.as_str()),
            ("code", code.as_str()),
            ("redirect_uri", state.config.github_redirect_url.as_str()),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let Some(access_token) = token.access_token else {
        // Usually an expired or reused code, e.g. after pressing back.
        tracing::warn!(reason = ?token.error_description, "GitHub token exchange failed");
        return Ok((
            StatusCode::BAD_REQUEST,
            jar,
            "Signing in with GitHub didn't complete. Please go back and try again.",
        )
            .into_response());
    };

    let url = format!("{}/user", github::API);
    let gh_user: GithubUser = github::request(&state.http, &url, Auth::User(&access_token))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    match db::user_for_github_user(&state.pool, gh_user.id, &gh_user.login).await? {
        Some(user) => {
            tracing::info!(login = %user.github_login, "editor signed in");
            let jar = jar.add(cookie(&state, SESSION_COOKIE, session_value(user.id)));
            if let Some(close) = purpose
                .as_deref()
                .and_then(crate::prs::close_pr::Pending::parse)
            {
                let res = crate::prs::close_pr::finish(&state, &user, &access_token, close).await?;
                return Ok((jar, res).into_response());
            }
            if let Some(p) = purpose
                .as_deref()
                .and_then(crate::prs::section_pr::Pending::parse)
            {
                let res = crate::prs::section_pr::finish(&state, &user, &access_token, p).await?;
                return Ok((jar, res).into_response());
            }
            if purpose.as_deref() == Some(PURPOSE_PR_SCAN) {
                if !user.is_admin() {
                    return Ok((StatusCode::FORBIDDEN, jar, "Admins only.").into_response());
                }
                let _ = crate::prs::history::spawn(
                    state.clone(),
                    Some(access_token),
                    &user.github_login,
                );
                return Ok((jar, Redirect::to("/admin#history")).into_response());
            }
            // A plain sign-in (no purpose) or "Check now": both wait for the GitHub App check.
            match purpose.as_deref() {
                None | Some(PURPOSE_APP_CHECK) => {
                    let to = github::app::check(&state, &user, &access_token).await;
                    Ok((jar, Redirect::to(to)).into_response())
                }
                Some(other) => {
                    tracing::warn!(purpose = other, "unknown sign-in purpose");
                    Ok((jar, Redirect::to("/")).into_response())
                }
            }
        }
        None => {
            tracing::warn!(login = %gh_user.login, "sign-in refused: not whitelisted");
            Ok((
                StatusCode::FORBIDDEN,
                jar,
                page(ForbiddenPage {
                    login: gh_user.login,
                }),
            )
                .into_response())
        }
    }
}

/// Also voids every other cookie of this user, so a copied one stops working too.
pub async fn logout(State(state): State<AppState>, jar: PrivateCookieJar) -> Response {
    if let Some(s) = session(&jar) {
        let signed_out = match state.pool.get().await {
            Ok(mut conn) => db::sign_out(&mut conn, s.user_id).await,
            Err(e) => Err(e.into()),
        };
        if let Err(e) = signed_out {
            return AppError(e).into_response();
        }
    }
    (end_session(jar), Redirect::to("/login")).into_response()
}

/// A signed-in user of any role. Read from the DB on every request, so deactivating someone
/// locks them out right away.
pub struct SignedIn(pub db::User);

impl<S> FromRequestParts<S> for SignedIn
where
    S: Send + Sync,
    AppState: FromRef<S>,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, s: &S) -> Result<Self, Self::Rejection> {
        let state = AppState::from_ref(s);
        let jar = PrivateCookieJar::<axum_extra::extract::cookie::Key>::from_headers(
            &parts.headers,
            state.key.clone(),
        );
        // Already looked up by `members_only` for this request.
        if let Some(user) = parts.extensions.get::<db::User>() {
            return Ok(SignedIn(user.clone()));
        }
        let s = session(&jar).ok_or_else(|| Redirect::to("/login").into_response())?;
        let user = match state.pool.get().await {
            Ok(mut conn) => db::session_user(&mut conn, &s).await,
            Err(e) => Err(e.into()),
        };
        match user {
            Ok(Some(user)) => Ok(SignedIn(user)),
            // Ended elsewhere: drop the cookie so later visits don't look it up again.
            Ok(None) => Err((end_session(jar), Redirect::to("/login")).into_response()),
            Err(e) => Err(AppError(e).into_response()),
        }
    }
}

/// In front of every non-public route, so a handler that forgets its role check is still
/// closed to strangers.
pub async fn members_only(
    SignedIn(user): SignedIn,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    req.extensions_mut().insert(user);
    next.run(req).await
}

/// A signed-in user passing `allowed`, or a 403 with `refusal`.
async fn require<S>(
    parts: &mut Parts,
    s: &S,
    allowed: fn(&db::User) -> bool,
    refusal: &'static str,
) -> Result<db::User, Response>
where
    S: Send + Sync,
    AppState: FromRef<S>,
{
    let SignedIn(user) = SignedIn::from_request_parts(parts, s).await?;
    if allowed(&user) {
        Ok(user)
    } else {
        Err((StatusCode::FORBIDDEN, refusal).into_response())
    }
}

/// An editor or admin; readers get a 403.
pub struct CanEdit(pub db::User);

impl<S> FromRequestParts<S> for CanEdit
where
    S: Send + Sync,
    AppState: FromRef<S>,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, s: &S) -> Result<Self, Self::Rejection> {
        require(
            parts,
            s,
            db::User::can_edit,
            "Readers can't change anything.",
        )
        .await
        .map(CanEdit)
    }
}

/// An admin; everyone else gets a 403.
pub struct IsAdmin(pub db::User);

impl<S> FromRequestParts<S> for IsAdmin
where
    S: Send + Sync,
    AppState: FromRef<S>,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, s: &S) -> Result<Self, Self::Rejection> {
        require(parts, s, db::User::is_admin, "Admins only.")
            .await
            .map(IsAdmin)
    }
}
