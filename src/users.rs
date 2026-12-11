//! Users page: everyone sees who has which role; admins add users, change roles and deactivate.

use askama::Template;
use axum::{
    Form,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;

use crate::{
    AppError, AppState,
    auth::{IsAdmin, SignedIn},
    db::{self, Role},
    github, page, store,
};

struct Row {
    id: i32,
    login: String,
    role: Role,
    /// Bound on first login or when added here; unbound rows came from EDITOR_WHITELIST.
    verified: bool,
    added: String,
    /// "2026-12-13 by @x" once deactivated.
    deactivated: Option<String>,
    is_me: bool,
}

#[derive(Template)]
#[template(path = "users.html")]
struct UsersPage {
    me: db::User,
    roles: &'static [Role],
    rows: Vec<Row>,
    message: Option<String>,
    error: Option<String>,
    new_handle: String,
    new_role: Role,
}

#[derive(Deserialize)]
pub struct UsersQuery {
    added: Option<String>,
    updated: Option<String>,
    deactivated: Option<String>,
}

pub async fn show(
    State(state): State<AppState>,
    SignedIn(me): SignedIn,
    Query(q): Query<UsersQuery>,
) -> Result<Response, AppError> {
    let message = match (q.added, q.updated, q.deactivated) {
        (Some(h), _, _) => Some(("Added", h)),
        (_, Some(h), _) => Some(("Updated", h)),
        (_, _, Some(h)) => Some(("Deactivated", h)),
        _ => None,
    };
    let form = (String::new(), Role::Editor);
    render(&state, &me, message, None, form, StatusCode::OK).await
}

/// `form` echoes the add-user handle and role after a failed attempt.
async fn render(
    state: &AppState,
    me: &db::User,
    message: Option<(&str, String)>,
    error: Option<String>,
    (new_handle, new_role): (String, Role),
    status: StatusCode,
) -> Result<Response, AppError> {
    let rows: Vec<Row> = db::list_users(&state.pool)
        .await?
        .into_iter()
        .map(|(e, by)| Row {
            is_me: e.id == me.id,
            id: e.id,
            login: e.github_login,
            role: e.role,
            verified: e.github_id.is_some(),
            added: e.created_at.format("%Y-%m-%d").to_string(),
            deactivated: e.deactivated_at.map(|at| match by {
                Some(by) => format!("{} by @{by}", at.format("%Y-%m-%d")),
                None => at.format("%Y-%m-%d").to_string(),
            }),
        })
        .collect();
    // The handle comes from the URL: echo it only if it names a real row, so links can't inject text.
    let message = message
        .filter(|(_, h)| rows.iter().any(|r| &r.login == h))
        .map(|(verb, h)| format!("{verb} @{h}."));
    Ok((
        status,
        page(UsersPage {
            me: me.clone(),
            roles: Role::ALL,
            rows,
            message,
            error,
            new_handle,
            new_role,
        }),
    )
        .into_response())
}

/// GitHub's rules: 1–39 alphanumerics or single hyphens, not at either end.
fn valid_handle(h: &str) -> bool {
    (1..=39).contains(&h.len())
        && h.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !h.starts_with('-')
        && !h.ends_with('-')
        && !h.contains("--")
}

#[derive(Deserialize)]
struct GithubAccount {
    login: String,
    id: i64,
    #[serde(rename = "type")]
    kind: String,
}

/// None when GitHub has no such account.
async fn lookup(state: &AppState, handle: &str) -> anyhow::Result<Option<GithubAccount>> {
    let url = format!("{}/users/{handle}", github::API);
    let res = github::request(
        &state.http,
        reqwest::Method::GET,
        &url,
        github::Auth::Public,
    )
    .send()
    .await?;
    if res.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    Ok(Some(res.error_for_status()?.json().await?))
}

/// Validates the form and verifies the handle on GitHub; Err is the message to show.
async fn check(state: &AppState, handle: &str) -> Result<GithubAccount, String> {
    if !valid_handle(handle) {
        return Err(format!("\"{handle}\" is not a valid GitHub handle."));
    }
    let account = match lookup(state, handle).await {
        Ok(Some(a)) => a,
        Ok(None) => return Err(format!("There is no GitHub user @{handle}.")),
        Err(e) => {
            tracing::warn!(error = %e, "GitHub user lookup failed");
            return Err(
                "Couldn't reach GitHub to verify the handle. Try again in a minute.".into(),
            );
        }
    };
    if account.kind != "User" {
        return Err(format!(
            "@{} is an organization, not a user.",
            account.login
        ));
    }
    Ok(account)
}

#[derive(Deserialize)]
pub struct AddForm {
    handle: String,
    role: Role,
}

pub async fn add(
    State(state): State<AppState>,
    IsAdmin(me): IsAdmin,
    Form(form): Form<AddForm>,
) -> Result<Response, AppError> {
    let handle = form.handle.trim().trim_start_matches('@').to_string();
    let role = form.role;
    let checked = match check(&state, &handle).await {
        Ok(account) => {
            let login = account.login.to_lowercase();
            match db::find_user(&state.pool, &login, account.id).await? {
                Some(existing) => Err(format!("@{existing} is already on the list.")),
                None => Ok((login, account.id)),
            }
        }
        Err(msg) => Err(msg),
    };
    let (login, id) = match checked {
        Ok(found) => found,
        Err(msg) => {
            let status = StatusCode::UNPROCESSABLE_ENTITY;
            return render(&state, &me, None, Some(msg), (handle, role), status).await;
        }
    };
    if let Err(e) = db::add_user(&state.pool, &login, id, role).await {
        if !store::is_unique_violation(&e) {
            return Err(e.into());
        }
        // Someone added the same account in the meantime.
        let msg = format!("@{login} is already on the list.");
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        return render(&state, &me, None, Some(msg), (handle, role), status).await;
    }
    tracing::info!(by = %me.github_login, %login, %role, "user added");
    Ok(Redirect::to(&format!("/users?added={login}")).into_response())
}

#[derive(Deserialize)]
pub struct RoleForm {
    role: Role,
}

pub async fn set_role(
    State(state): State<AppState>,
    IsAdmin(me): IsAdmin,
    Path(id): Path<i32>,
    Form(form): Form<RoleForm>,
) -> Result<Response, AppError> {
    let fail = |msg: &str| {
        let form = (String::new(), Role::Editor);
        render(
            &state,
            &me,
            None,
            Some(msg.into()),
            form,
            StatusCode::UNPROCESSABLE_ENTITY,
        )
    };
    // Keeps at least one admin around: the one making changes.
    if id == me.id {
        return fail("You can't change your own role.").await;
    }
    match db::set_role(&state.pool, id, form.role).await? {
        Some(login) => {
            tracing::info!(by = %me.github_login, %login, role = %form.role, "role changed");
            Ok(Redirect::to(&format!("/users?updated={login}")).into_response())
        }
        None => Ok(StatusCode::NOT_FOUND.into_response()),
    }
}

pub async fn deactivate(
    State(state): State<AppState>,
    IsAdmin(me): IsAdmin,
    Path(id): Path<i32>,
) -> Result<Response, AppError> {
    // Keeps at least one admin around: the one making changes.
    if id == me.id {
        let form = (String::new(), Role::Editor);
        let msg = "You can't deactivate yourself.".to_string();
        return render(
            &state,
            &me,
            None,
            Some(msg),
            form,
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    }
    match db::deactivate(&state.pool, id, me.id).await? {
        Some(login) => {
            tracing::info!(by = %me.github_login, %login, "user deactivated");
            Ok(Redirect::to(&format!("/users?deactivated={login}")).into_response())
        }
        None => Ok(StatusCode::NOT_FOUND.into_response()),
    }
}

#[cfg(test)]
mod tests {
    use super::valid_handle;

    #[test]
    fn github_handles() {
        for ok in ["a", "extrawurst", "rust-lang", "a1-b2", &"x".repeat(39)] {
            assert!(valid_handle(ok), "{ok}");
        }
        for bad in [
            "",
            "-a",
            "a-",
            "a--b",
            "a_b",
            "a b",
            "ä",
            &"x".repeat(40),
            "../x",
        ] {
            assert!(!valid_handle(bad), "{bad}");
        }
    }
}
