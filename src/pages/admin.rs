//! Admin page: the repo import and the PR history scan.

use std::sync::PoisonError;

use askama::Template;
use axum::{
    extract::State,
    response::{IntoResponse, Redirect, Response},
};

use crate::{AppError, AppState, auth::IsAdmin, db, job::Status, page, twir::import};

#[derive(Template)]
#[template(path = "admin.html")]
struct AdminPage {
    me: db::User,
    import: Status,
    scan: Status,
}

pub async fn show(State(state): State<AppState>, IsAdmin(me): IsAdmin) -> Response {
    page(AdminPage {
        me,
        import: state
            .import
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
        scan: state
            .pr_scan
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
    })
}

/// A fresh GitHub sign-in hands the job a token; see auth::callback.
pub async fn start_pr_scan(
    State(state): State<AppState>,
    IsAdmin(me): IsAdmin,
    jar: axum_extra::extract::PrivateCookieJar,
) -> Result<Response, AppError> {
    if state
        .pr_scan
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .running
    {
        return Ok(Redirect::to("/admin#history").into_response());
    }
    tracing::info!(by = %me.github_login, "PR scan requested");
    crate::auth::authorize(&state, jar, Some(crate::auth::PURPOSE_PR_SCAN))
}

pub async fn start_import(State(state): State<AppState>, IsAdmin(me): IsAdmin) -> Response {
    tracing::info!(by = %me.github_login, "import requested");
    import::spawn(state);
    Redirect::to("/admin#import").into_response()
}
