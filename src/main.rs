mod auth;
mod config;
mod db;
mod github;
mod job;
mod links;
mod metrics;
mod pages;
mod prs;
mod schema;
mod store;
mod twir;

use std::sync::Arc;

use links::fetch;
use pages::{admin, assets, guide, issues, items, sources, users};
use prs::{close_pr, history, open_prs, section_pr};
use twir::{export, import};

use askama::Template;
use axum::{
    Router,
    extract::FromRef,
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use axum_extra::extract::cookie::Key;

use crate::{config::Config, db::DbPool};

#[derive(Clone)]
pub struct AppState {
    config: Arc<Config>,
    pool: DbPool,
    key: Key,
    http: reqwest::Client,
    /// For fetching submitted links: browser-ish UA, short timeout.
    link_client: reqwest::Client,
    import: job::SharedStatus,
    pr_scan: job::SharedStatus,
    open_prs: Arc<open_prs::OpenPrs>,
}

impl FromRef<AppState> for Key {
    fn from_ref(state: &AppState) -> Self {
        state.key.clone()
    }
}

/// Logs the cause and shows the user a generic 500.
pub struct AppError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        tracing::error!(error = ?self.0, "request failed");
        (StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong").into_response()
    }
}

pub fn page(t: impl Template) -> Response {
    match t.render() {
        Ok(html) => Html(html).into_response(),
        Err(e) => AppError(e.into()).into_response(),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "twix=info".into()),
        )
        .init();

    let config = Config::from_env()?;
    metrics::init();
    let pool = init_db(&config.database_url).await?;
    db::seed_users(&pool, &config.editor_whitelist).await?;
    tracing::info!(editors = ?config.editor_whitelist, "database ready");

    let state = AppState {
        key: Key::from(&config.session_key),
        http: reqwest::Client::builder()
            .user_agent("twix")
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(30))
            .build()?,
        link_client: fetch::fetch_client(),
        import: Default::default(),
        pr_scan: Default::default(),
        open_prs: Default::default(),
        config: Arc::new(config),
        pool,
    };
    // CLI commands. None of them touch submitters, votes or edits.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(cmd) = args.first() {
        use anyhow::Context;
        let full = args.iter().any(|a| a == "--full");
        let out = match cmd.as_str() {
            // Same code path as the button; --full re-fetches already imported issues.
            "import" => import::run(&state, full).await?,
            // Recompute duplicate keys in place after changing the rules in links.rs.
            "rekey" => store::rekey(&mut *state.pool.get().await?).await?,
            // PR history scan outside the web app, e.g. GITHUB_TOKEN=$(gh auth token) twix scan-prs
            "scan-prs" => {
                let token = github::configured_token().context("GITHUB_TOKEN is not set")?;
                history::run(&state, github::Auth::User(&token), full).await?
            }
            // One open-PR sync, as the server does every 10 minutes.
            "sync-prs" => open_prs::sync(&state).await?,
            other => anyhow::bail!(
                "unknown command {other:?} (expected import [--full], rekey, scan-prs [--full] \
                 or sync-prs)"
            ),
        };
        tracing::info!(command = %cmd, "{out}");
        return Ok(());
    }

    let port = state.config.port;
    // Dev login signs anyone in, so it only ever listens on loopback.
    let host = match &state.config.dev_login {
        Some(login) => {
            tracing::warn!(%login, "DEV_LOGIN set: sign-in skips GitHub, listening on localhost only");
            "127.0.0.1"
        }
        None => "0.0.0.0",
    };
    open_prs::spawn_loop(state.clone());
    metrics::spawn_upkeep();
    // A port of its own, so the public ingress never serves it.
    if let Some(metrics_port) = state.config.metrics_port {
        let listener = tokio::net::TcpListener::bind((host, metrics_port)).await?;
        tracing::info!("metrics on http://localhost:{metrics_port}/metrics");
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, metrics::router()).await {
                tracing::error!(error = ?e, "metrics server stopped");
            }
        });
    }

    let app = app(state);

    let listener = tokio::net::TcpListener::bind((host, port)).await?;
    tracing::info!("listening on http://localhost:{port}");
    axum::serve(listener, app).await?;
    Ok(())
}

/// Routes anyone may reach. Everything else is behind `auth::members_only`.
const PUBLIC: [&str; 7] = [
    "/",
    "/login",
    "/logout",
    "/auth/github",
    "/auth/github/callback",
    "/static/{*path}",
    "/healthz",
];

fn app(state: AppState) -> Router {
    let public = Router::new()
        .route(PUBLIC[0], get(auth::login_page))
        .route(PUBLIC[1], get(auth::login_page))
        .route(PUBLIC[2], post(auth::logout))
        .route(PUBLIC[3], get(auth::start))
        .route(PUBLIC[4], get(auth::callback))
        .route(PUBLIC[5], get(assets::serve))
        .route(PUBLIC[6], get(|| async { "ok" }));

    let members = Router::new()
        .route("/community", get(items::index))
        .route(
            "/community/submit",
            get(items::submit_form).post(items::submit_create),
        )
        .route("/community/submit/check", get(items::submit_check))
        .route("/community/items/{id}", get(sources::item))
        .route("/community/items/{id}/rate", post(items::rate))
        .route("/community/pr-links/{id}/rate", post(items::rate_pr_link))
        .route("/community/items/{id}/collapse", post(items::collapse))
        .route("/community/prs/{number}/collapse", post(items::collapse_pr))
        .route(
            "/community/pr-links/{id}/edit",
            get(items::pr_link_edit_form).post(items::pr_link_edit_save),
        )
        .route("/community/prs/refresh", post(items::refresh_prs))
        .route(
            "/community/prs/{number}/close",
            get(close_pr::confirm).post(close_pr::start),
        )
        .route(
            "/community/items/{id}/edit",
            get(items::edit_form).post(items::edit_save),
        )
        .route(
            "/community/section-pr",
            get(section_pr::preview).post(section_pr::start),
        )
        .route("/community/export", get(export::show))
        .route("/community/export.md", get(export::raw))
        .route("/community/domains", get(sources::domains))
        .route("/community/domains/{domain}", get(sources::domain))
        .route("/community/contributors", get(sources::contributors))
        .route("/community/contributors/{login}", get(sources::github))
        .route("/community/editors", get(sources::editors))
        .route("/community/editors/{login}", get(sources::editor))
        .route("/community/guide", get(guide::show))
        .route("/community/issues", get(issues::archive))
        .route("/community/issues/{id}", get(issues::show))
        .route("/github-app/check", post(github::app::start))
        .route("/users", get(users::show).post(users::add))
        .route("/users/{id}/role", post(users::set_role))
        .route("/users/{id}/deactivate", post(users::deactivate))
        .route("/admin", get(admin::show))
        .route("/admin/import", post(admin::start_import))
        .route("/admin/pr-scan", post(admin::start_pr_scan))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::members_only,
        ));

    public
        .merge(members)
        .layer(axum::middleware::from_fn(guard))
        .layer(metrics::layer())
        .with_state(state)
}

/// Neon may be cold or briefly down during a deploy: retry instead of crash-looping the pod.
async fn init_db(url: &str) -> anyhow::Result<DbPool> {
    let mut wait = std::time::Duration::from_secs(2);
    for attempt in 1.. {
        match db::init(url).await {
            Ok(pool) => return Ok(pool),
            Err(e) if attempt < 6 => {
                tracing::warn!(attempt, error = ?e, "database not ready, retrying");
                tokio::time::sleep(wait).await;
                wait *= 2;
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// Refuses cross-site writes (CSRF) and sets browser security headers on every response.
async fn guard(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    use axum::http::{HeaderValue, Method, header};
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        let headers = req.headers();
        let text = |name| {
            headers
                .get(name)
                .and_then(|v: &HeaderValue| v.to_str().ok())
        };
        // SameSite=Lax still lets sibling subdomains post; browsers say where a request came from.
        let same_site = match text(header::HeaderName::from_static("sec-fetch-site")) {
            Some(site) => site == "same-origin",
            None => match text(header::ORIGIN) {
                Some(origin) => {
                    origin.split_once("://").map(|(_, host)| host) == text(header::HOST)
                }
                None => true, // not a browser
            },
        };
        if !same_site {
            return (StatusCode::FORBIDDEN, "Cross-site request refused.").into_response();
        }
    }
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "strict-origin-when-cross-origin"),
        (header::STRICT_TRANSPORT_SECURITY, "max-age=31536000"),
        (
            header::CONTENT_SECURITY_POLICY,
            // github.com: the PR-scan form redirects into GitHub's sign-in.
            "script-src 'self' https://cdn.usefathom.com; object-src 'none'; base-uri 'self'; \
             frame-ancestors 'none'; form-action 'self' https://github.com",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every non-public route, with a sample path and its method.
    const MEMBERS: &[(&str, &str)] = &[
        ("GET", "/community"),
        ("GET", "/community/submit"),
        ("POST", "/community/submit"),
        ("GET", "/community/submit/check?url=https://example.com"),
        ("GET", "/community/items/1"),
        ("POST", "/community/items/1/rate"),
        ("POST", "/community/pr-links/1/rate"),
        ("POST", "/community/items/1/collapse"),
        ("POST", "/community/prs/1/collapse"),
        ("GET", "/community/pr-links/1/edit"),
        ("POST", "/community/pr-links/1/edit"),
        ("GET", "/community/prs/1/close"),
        ("POST", "/community/prs/1/close"),
        ("POST", "/community/prs/refresh"),
        ("GET", "/community/section-pr"),
        ("POST", "/community/section-pr"),
        ("GET", "/community/items/1/edit"),
        ("POST", "/community/items/1/edit"),
        ("GET", "/community/export"),
        ("GET", "/community/export.md"),
        ("GET", "/community/domains"),
        ("GET", "/community/domains/example.com"),
        ("GET", "/community/contributors"),
        ("GET", "/community/contributors/someone"),
        ("GET", "/community/editors"),
        ("GET", "/community/editors/someone"),
        ("GET", "/community/guide"),
        ("GET", "/community/issues"),
        ("GET", "/community/issues/1"),
        ("POST", "/github-app/check"),
        ("GET", "/users"),
        ("POST", "/users"),
        ("POST", "/users/1/role"),
        ("POST", "/users/1/deactivate"),
        ("GET", "/admin"),
        ("POST", "/admin/import"),
        ("POST", "/admin/pr-scan"),
    ];

    async fn serve() -> String {
        serve_with(db::unconnected_pool()).await
    }

    async fn serve_with(pool: DbPool) -> String {
        let config = Config {
            github_client_id: "id".into(),
            github_client_secret: "secret".into(),
            github_redirect_url: "http://localhost/auth/github/callback".into(),
            session_key: vec![7; 64],
            database_url: String::new(),
            editor_whitelist: vec![],
            port: 0,
            metrics_port: None,
            dev_login: None,
        };
        let state = AppState {
            key: Key::from(&config.session_key),
            http: reqwest::Client::new(),
            link_client: fetch::fetch_client(),
            import: Default::default(),
            pr_scan: Default::default(),
            open_prs: Default::default(),
            config: Arc::new(config),
            pool,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app(state)).await.unwrap() });
        format!("http://{addr}")
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    }

    /// Without a valid session every member route redirects to /login, before touching the DB.
    #[tokio::test]
    async fn members_only_routes_refuse_strangers() {
        let base = serve().await;
        let http = client();
        for cookie in [None, Some("twix_session=forged.12345")] {
            for (method, path) in MEMBERS {
                let mut req = http.request(method.parse().unwrap(), format!("{base}{path}"));
                if let Some(c) = cookie {
                    req = req.header("Cookie", c);
                }
                let res = req.send().await.unwrap();
                let location = res
                    .headers()
                    .get("location")
                    .map(|l| l.to_str().unwrap().to_owned());
                assert!(
                    res.status().is_redirection() && location.as_deref() == Some("/login"),
                    "{method} {path} with cookie {cookie:?}: {} {location:?}",
                    res.status()
                );
            }
        }
    }

    #[tokio::test]
    async fn public_routes_stay_reachable() {
        let base = serve().await;
        let http = client();
        for path in ["/", "/login", "/healthz", "/static/app.css"] {
            let res = http.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(res.status(), 200, "{path}");
        }
    }

    #[tokio::test]
    async fn anonymous_visits_leave_the_database_alone() {
        let tries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = serve_with(db::unconnected_pool_counting(tries.clone())).await;
        let http = client();
        for path in ["/", "/login", "/healthz", "/community"] {
            http.get(format!("{base}{path}")).send().await.unwrap();
        }
        assert_eq!(tries.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    /// Against the test database (`just test-db`): rows here are committed, so it cleans up.
    mod db_tests {
        use super::*;
        use axum_extra::extract::cookie::{Cookie, PrivateCookieJar};
        use diesel::prelude::*;
        use diesel_async::RunQueryDsl;

        #[tokio::test]
        async fn a_cookie_of_an_ended_session_is_dropped() {
            use crate::schema::users::dsl as u;
            let Some(url) = db::test_database_url().await else {
                return;
            };
            let pool = db::pool(&url).await.unwrap();
            let mut conn = pool.get().await.unwrap();
            let login = "zz-ended-session";
            diesel::delete(u::users.filter(u::github_login.eq(login)))
                .execute(&mut conn)
                .await
                .unwrap();
            // A reader: a leftover row after a failed run grants nothing.
            let id: i32 = diesel::insert_into(u::users)
                .values((u::github_login.eq(login), u::role.eq(db::Role::Reader)))
                .returning(u::id)
                .get_result(&mut conn)
                .await
                .unwrap();
            // Signed in a minute ago, then signed out on another device.
            let issued = chrono::Utc::now().timestamp() - 60;
            let set = PrivateCookieJar::new(Key::from(&[7; 64]))
                .add(Cookie::new("twix_session", format!("{id}.{issued}")))
                .into_response();
            let cookie = set.headers()[axum::http::header::SET_COOKIE]
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_string();
            db::sign_out(&mut conn, id).await.unwrap();

            let base = serve_with(pool.clone()).await;
            for path in ["/", "/community"] {
                let res = client()
                    .get(format!("{base}{path}"))
                    .header(axum::http::header::COOKIE, &cookie)
                    .send()
                    .await
                    .unwrap();
                let dropped = res
                    .headers()
                    .get_all(axum::http::header::SET_COOKIE)
                    .iter()
                    .filter_map(|v| v.to_str().ok())
                    .any(|v| v.starts_with("twix_session=") && v.contains("Max-Age=0"));
                assert!(dropped, "{path}: {:?}", res.headers());
            }
            diesel::delete(u::users.find(id))
                .execute(&mut conn)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn requests_are_counted_per_route_and_probes_as_unmatched() {
        let base = serve().await;
        let http = client();
        for path in ["/login", "/wp-login.php", "/healthz", "/static/app.css"] {
            http.get(format!("{base}{path}")).send().await.unwrap();
        }
        let text = metrics::render();
        assert!(text.contains("endpoint=\"/login\""), "{text}");
        assert!(text.contains("endpoint=\"unmatched\""), "{text}");
        assert!(text.contains("# HELP twix_http_requests_total"), "{text}");
        for ignored in ["wp-login", "/healthz", "/static"] {
            assert!(!text.contains(ignored), "{ignored}: {text}");
        }
    }

    #[tokio::test]
    async fn cross_site_writes_are_refused() {
        let base = serve().await;
        let http = client();
        let res = http
            .post(format!("{base}/logout"))
            .header("Sec-Fetch-Site", "cross-site")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403);
        let res = http
            .post(format!("{base}/logout"))
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403);
    }
}
