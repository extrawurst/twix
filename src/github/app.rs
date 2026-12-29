//! Which features the GitHub App's permissions on the TWIR repo allow, checked with an editor's
//! token.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use axum::{extract::State, response::Response};
use axum_extra::extract::PrivateCookieJar;

use crate::{
    AppError, AppState,
    auth::{self, CanEdit},
    db,
    github::{self, Auth},
    store,
};

const KEY: &str = "github_app";

/// Where an editor installs the app, e.g. on their own fork for the section PR.
pub const INSTALL_URL: &str = "https://github.com/apps/this-week-in-x/installations/new";

/// The last check's findings, stored as JSON in app_state.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Diagnosis {
    pub checked_at: DateTime<Utc>,
    pub checked_by: String,
    /// Accounts the app is installed on that the checking editor can see.
    pub seen_on: Vec<String>,
    /// The installation on the repo's owner, if any.
    pub install: Option<Install>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Install {
    /// "all" or "selected" repositories.
    pub selection: String,
    pub repo_included: bool,
    pub permissions: BTreeMap<String, String>,
}

impl Install {
    /// Permissions below what `needs` asks for.
    fn missing(&self, needs: &[(&str, &str)]) -> Vec<String> {
        needs
            .iter()
            .filter(|(name, want)| {
                level(self.permissions.get(*name).map_or("", String::as_str)) < level(want)
            })
            .map(|(name, want)| match self.permissions.get(*name) {
                Some(has) => format!("{name}: {want} (has {has})"),
                None => format!("{name}: {want}"),
            })
            .collect()
    }
}

/// A feature and the app permissions it needs on the repo.
pub struct Feature {
    pub name: &'static str,
    pub planned: bool,
    pub needs: &'static [(&'static str, &'static str)],
}

pub const SIGN_IN: Feature = Feature {
    name: "Sign in with GitHub",
    planned: false,
    needs: &[],
};

pub const CLOSE_PRS: Feature = Feature {
    name: "Close community PRs with a standard reply",
    planned: false,
    needs: &[("pull_requests", "write")],
};

pub const OPEN_SECTION_PR: Feature = Feature {
    name: "Open the community section PR",
    planned: false,
    needs: &[("contents", "write"), ("pull_requests", "write")],
};

/// As listed on the home page.
pub const FEATURES: [Feature; 3] = [SIGN_IN, CLOSE_PRS, OPEN_SECTION_PR];

fn level(l: &str) -> u8 {
    match l {
        "read" => 1,
        "write" => 2,
        "admin" => 3,
        _ => 0,
    }
}

impl Diagnosis {
    /// What's missing for `needs`; empty means the feature works.
    pub fn missing(&self, needs: &[(&str, &str)]) -> Vec<String> {
        if needs.is_empty() {
            return vec![];
        }
        let owner = github::owner();
        let Some(i) = &self.install else {
            return vec![format!("app not installed on {owner}")];
        };
        if !i.repo_included {
            return vec![format!(
                "{} not among the installation's repositories",
                github::repo()
            )];
        }
        i.missing(needs)
    }

    /// An editor whose token can't see the installation must not hide it from everyone:
    /// "not installed" only replaces a found installation if the same person found it.
    pub fn replaces(&self, last: &Diagnosis) -> bool {
        self.install.is_some() || last.install.is_none() || last.checked_by == self.checked_by
    }

    pub fn allows(&self, feature: &Feature) -> bool {
        self.missing(feature.needs).is_empty()
    }
}

pub async fn load(conn: &mut store::Conn) -> anyhow::Result<Option<Diagnosis>> {
    Ok(store::app_state_get(conn, KEY)
        .await?
        .and_then(|v| serde_json::from_str(&v).ok()))
}

/// The last check found what `feature` needs.
pub async fn last_check_allows(conn: &mut store::Conn, feature: &Feature) -> anyhow::Result<bool> {
    Ok(load(conn).await?.is_some_and(|d| d.allows(feature)))
}

#[derive(Deserialize)]
struct Installations {
    installations: Vec<Installation>,
}

#[derive(Deserialize)]
struct Installation {
    id: i64,
    account: Account,
    repository_selection: String,
    #[serde(default)]
    permissions: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Account {
    login: String,
}

#[derive(Deserialize)]
struct Repos {
    repositories: Vec<RepoName>,
}

#[derive(Deserialize)]
struct RepoName {
    full_name: String,
}

/// Asks GitHub which installations of the app this user's token can see.
pub async fn diagnose(
    http: &reqwest::Client,
    api: &str,
    token: &str,
    login: &str,
) -> anyhow::Result<Diagnosis> {
    let (seen_on, install) = installation(http, api, token, github::repo()).await?;
    Ok(Diagnosis {
        checked_at: Utc::now(),
        checked_by: login.to_owned(),
        seen_on,
        install,
    })
}

/// The editor's own fork, which the section PR uses until the app is on the TWIR repo.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ForkCheck {
    pub checked_at: DateTime<Utc>,
    /// "login/name", named like the TWIR repo.
    pub fork: String,
    /// What keeps twix from pushing the section branch there; empty means it can.
    pub missing: Vec<String>,
}

pub fn fork_of(login: &str) -> String {
    format!("{login}/{}", github::name())
}

fn fork_key(login: &str) -> String {
    format!("github_app_fork:{}", login.to_ascii_lowercase())
}

pub async fn load_fork(conn: &mut store::Conn, login: &str) -> anyhow::Result<Option<ForkCheck>> {
    Ok(store::app_state_get(conn, &fork_key(login))
        .await?
        .and_then(|v| serde_json::from_str(&v).ok()))
}

/// The fork as this user sees it, and what keeps the app from pushing there: it must be a
/// fork of the TWIR repo they can push to, with the app installed on it with contents write.
pub async fn fork_missing(
    http: &reqwest::Client,
    api: &str,
    token: &str,
    fork: &str,
) -> anyhow::Result<(Option<github::RepoInfo>, Vec<String>)> {
    let info = github::repo_info_of(http, api, fork, Auth::User(token))
        .await
        .map_err(anyhow::Error::msg)?
        .filter(|i| {
            i.parent
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(github::repo()))
        });
    let missing = match &info {
        None => vec![format!("no fork of {} at {fork}", github::repo())],
        Some(i) if !i.push => vec![format!("no push access to {fork}")],
        Some(_) => {
            let owner = fork.split_once('/').map_or("", |(o, _)| o);
            match installation(http, api, token, fork).await?.1 {
                None => vec![format!("app not installed on {owner}")],
                Some(i) if !i.repo_included => {
                    vec![format!("{fork} not among the installation's repositories")]
                }
                Some(i) => i.missing(&[("contents", "write")]),
            }
        }
    };
    Ok((info, missing))
}

/// Saves what the last look at this editor's fork found, for the home page and the preview.
pub async fn save_fork(
    conn: &mut store::Conn,
    login: &str,
    fork: &str,
    missing: Vec<String>,
) -> anyhow::Result<()> {
    let f = ForkCheck {
        checked_at: Utc::now(),
        fork: fork.to_owned(),
        missing,
    };
    store::app_state_set(conn, &fork_key(login), &serde_json::to_string(&f)?).await
}

/// The accounts the app is installed on that this user's token sees, and the installation on
/// `full_name`'s owner, if any.
async fn installation(
    http: &reqwest::Client,
    api: &str,
    token: &str,
    full_name: &str,
) -> anyhow::Result<(Vec<String>, Option<Install>)> {
    let owner = full_name.split_once('/').map_or("", |(o, _)| o);
    let get = |url: String| github::request(http, &url, Auth::User(token));
    let list: Installations = get(format!("{api}/user/installations?per_page=100"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let seen_on = list
        .installations
        .iter()
        .map(|i| i.account.login.clone())
        .collect();
    let mut install = None;
    if let Some(i) = list
        .installations
        .into_iter()
        .find(|i| i.account.login.eq_ignore_ascii_case(owner))
    {
        let repo_included = i.repository_selection == "all" || {
            let repos: Repos = get(format!(
                "{api}/user/installations/{}/repositories?per_page=100",
                i.id
            ))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
            repos
                .repositories
                .iter()
                .any(|r| r.full_name.eq_ignore_ascii_case(full_name))
        };
        install = Some(Install {
            selection: i.repository_selection,
            repo_included,
            permissions: i.permissions,
        });
    }
    Ok((seen_on, install))
}

/// "Check now": signs in again for a fresh token, since twix keeps none.
pub async fn start(
    State(state): State<AppState>,
    CanEdit(me): CanEdit,
    jar: PrivateCookieJar,
) -> Result<Response, AppError> {
    tracing::info!(by = %me.github_login, "GitHub App check requested");
    auth::authorize(&state, jar, Some(auth::PURPOSE_APP_CHECK))
}

/// Runs the check with the fresh token and returns where to redirect.
pub async fn check(state: &AppState, user: &db::User, token: &str) -> &'static str {
    // Readers usually can't see the repo, so their answer would wrongly read "not installed".
    if !user.can_edit() {
        return "/";
    }
    let run = async {
        let d = diagnose(&state.http, github::API, token, &user.github_login).await?;
        let mut conn = state.pool.get().await?;
        if load(&mut conn).await?.is_none_or(|last| d.replaces(&last)) {
            store::app_state_set(&mut conn, KEY, &serde_json::to_string(&d)?).await?;
        }
        anyhow::Ok(d)
    };
    let result = match tokio::time::timeout(std::time::Duration::from_secs(10), run).await {
        Ok(r) => r,
        Err(_) => Err(anyhow::anyhow!("timed out")),
    };
    // The fork only matters while the app can't write to the TWIR repo. A failed look at it
    // leaves no result, so the home page keeps offering "Check now".
    if let Ok(d) = &result
        && !d.allows(&OPEN_SECTION_PR)
    {
        let fork = fork_of(&user.github_login);
        let look = async {
            let (_, missing) = fork_missing(&state.http, github::API, token, &fork).await?;
            let mut conn = state.pool.get().await?;
            save_fork(&mut conn, &user.github_login, &fork, missing).await
        };
        match tokio::time::timeout(std::time::Duration::from_secs(10), look).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(error = %e, %fork, "fork check failed"),
            Err(_) => tracing::warn!(%fork, "fork check timed out"),
        }
    }
    match result.map(|d| d.allows(&CLOSE_PRS)) {
        Ok(can_close) => {
            tracing::info!(can_close, "GitHub App check");
            "/#github-app"
        }
        Err(e) => {
            tracing::warn!(error = %e, "GitHub App check failed");
            "/?check=failed#github-app"
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{Json, Router, routing::get};
    use serde_json::{Value, json};

    use super::*;

    /// Serves fixed JSON for /user/installations and installation 7's repositories.
    async fn serve(list: Value, repos: Value) -> String {
        let app = Router::new()
            .route(
                "/user/installations",
                get(move || async move { Json(list) }),
            )
            .route(
                "/user/installations/7/repositories",
                get(move || async move { Json(repos) }),
            );
        github::mock::listen(app).await
    }

    fn install(owner: &str, selection: &str, prs: &str) -> Value {
        json!({ "installations": [{
            "id": 7,
            "account": { "login": owner },
            "repository_selection": selection,
            "permissions": { "pull_requests": prs, "metadata": "read" },
        }]})
    }

    #[tokio::test]
    async fn close_needs_the_repo_and_pr_write() {
        let http = reqwest::Client::new();
        let twir = json!({ "repositories": [{ "full_name": "rust-lang/this-week-in-rust" }] });
        let other = json!({ "repositories": [{ "full_name": "rust-lang/rust" }] });
        for (list, repos, want) in [
            (json!({ "installations": [] }), twir.clone(), false),
            (install("rust-lang", "all", "write"), other.clone(), true),
            (
                install("rust-lang", "selected", "write"),
                twir.clone(),
                true,
            ),
            (install("rust-lang", "selected", "write"), other, false),
            (install("rust-lang", "all", "read"), twir.clone(), false),
            (install("rust-lang", "all", "admin"), twir.clone(), true),
            (install("extrawurst", "all", "write"), twir, false),
        ] {
            let api = serve(list.clone(), repos).await;
            let d = diagnose(&http, &api, "token", "ed").await.unwrap();
            assert_eq!(d.allows(&CLOSE_PRS), want, "{list}");
        }
    }

    #[test]
    fn only_the_finder_can_unsee_an_installation() {
        let at = |by: &str, install: bool| Diagnosis {
            checked_at: Utc::now(),
            checked_by: by.into(),
            seen_on: vec![],
            install: install.then(|| Install {
                selection: "all".into(),
                repo_included: true,
                permissions: BTreeMap::new(),
            }),
        };
        assert!(!at("bob", false).replaces(&at("ann", true)));
        assert!(at("ann", false).replaces(&at("ann", true)));
        assert!(at("bob", true).replaces(&at("ann", true)));
        assert!(at("bob", false).replaces(&at("ann", false)));
    }

    #[test]
    fn missing_names_what_to_grant() {
        let mut d = Diagnosis {
            checked_at: Utc::now(),
            checked_by: "ed".into(),
            seen_on: vec!["extrawurst".into()],
            install: None,
        };
        let close = CLOSE_PRS.needs;
        assert_eq!(d.missing(SIGN_IN.needs), Vec::<String>::new());
        assert_eq!(d.missing(close), ["app not installed on rust-lang"]);
        d.install = Some(Install {
            selection: "selected".into(),
            repo_included: true,
            permissions: [("pull_requests".into(), "read".into())].into(),
        });
        assert_eq!(d.missing(close), ["pull_requests: write (has read)"]);
        assert_eq!(
            d.missing(OPEN_SECTION_PR.needs),
            ["contents: write", "pull_requests: write (has read)"]
        );
    }
}
