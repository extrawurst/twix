//! Editing a draft item or a link proposed by an open PR.

use askama::Template;
use axum::{
    Form,
    extract::{Path, State},
    response::{IntoResponse, Redirect, Response},
};

use super::submit::SubmitForm;
use crate::{
    AppError, AppState,
    auth::CanEdit,
    db, page,
    store::{self},
};

#[derive(Template)]
#[template(path = "edit.html")]
struct EditPage {
    me: db::User,
    /// Where the form posts and where Cancel goes.
    action: String,
    back: String,
    /// A contributor PR's link: its URL can't change, PRs are matched by it.
    url_fixed: bool,
    form: SubmitForm,
    error: Option<String>,
}

pub async fn edit_form(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Path(id): Path<i32>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let Some(item) = store::draft_item(&mut conn, id).await? else {
        return Ok(Redirect::to("/community").into_response());
    };
    Ok(page(EditPage {
        me: editor,
        action: format!("/community/items/{id}/edit"),
        back: format!("/community#item-{id}"),
        url_fixed: false,
        form: SubmitForm {
            url: item.url,
            title: item.title,
            category: item.category,
            tags: item.tags,
            author: item.author_github.unwrap_or_default(),
            force: None,
        },
        error: None,
    }))
}

pub async fn edit_save(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Path(id): Path<i32>,
    Form(form): Form<SubmitForm>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let Some(item) = store::draft_item(&mut conn, id).await? else {
        return Ok(Redirect::to("/community").into_response());
    };
    let invalid = |form: SubmitForm, msg: &str| {
        page(EditPage {
            me: editor.clone(),
            action: format!("/community/items/{id}/edit"),
            back: format!("/community#item-{id}"),
            url_fixed: false,
            form,
            error: Some(msg.into()),
        })
    };

    // Imported items may carry legacy categories; keep those unless changed.
    let link = match form.validate(Some(&item.category)) {
        Ok(link) => link,
        Err(msg) => return Ok(invalid(form, msg)),
    };
    if link.key != item.url_key {
        // A different link drops its votes, which the lock is there to keep.
        if store::item_has_votes(&mut conn, id).await?
            && let Some(pr) = super::list::voting_locked_by(&state, &mut conn).await?
        {
            let msg = format!(
                "The URL can't change while community PR #{pr} is open or merged: that would \
                 clear the link's votes. Title, category, tags and author can."
            );
            return Ok(invalid(form, &msg));
        }
        let seen = store::find_by_keys(&mut conn, std::slice::from_ref(&link.key)).await?;
        if seen.iter().any(|s| s.issue_id == item.issue_id) {
            return Ok(invalid(
                form,
                "That URL is already another link in this draft.",
            ));
        }
    }

    let edit = store::ItemEdit {
        url: link.url,
        url_key: link.key,
        domain: link.domain,
        title: form.title.trim().to_string(),
        tags: form.tags.trim().to_string(),
        author_github: form.author(),
        category: form.category.clone(),
    };
    match store::update_item(&mut conn, id, edit, editor.id).await {
        Ok(()) => {}
        // Lost a race with someone adding or editing to the same URL.
        Err(e) if store::is_unique_violation(&e) => {
            return Ok(invalid(
                form,
                "That URL is already another link in this draft.",
            ));
        }
        Err(e) => return Err(e.into()),
    }
    tracing::info!(by = %editor.github_login, id, "link edited");
    Ok(Redirect::to(&format!("/community#item-{id}")).into_response())
}

/// Edits a contributor PR's link before it's exported; the section PR writes the edited line.
pub async fn pr_link_edit_form(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Path(id): Path<i32>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let Some(link) = store::open_pr_link(&mut conn, id).await? else {
        return Ok(Redirect::to("/community").into_response());
    };
    Ok(page(EditPage {
        me: editor,
        action: format!("/community/pr-links/{id}/edit"),
        back: format!("/community#pr-link-{id}"),
        url_fixed: true,
        form: SubmitForm {
            url: link.url,
            title: link.title,
            category: link.category,
            tags: link.tags,
            author: link.author_github.unwrap_or_default(),
            force: None,
        },
        error: None,
    }))
}

pub async fn pr_link_edit_save(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Path(id): Path<i32>,
    Form(mut form): Form<SubmitForm>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let Some(link) = store::open_pr_link(&mut conn, id).await? else {
        return Ok(Redirect::to("/community").into_response());
    };
    form.url.clone_from(&link.url);
    if let Err(msg) = form.validate(Some(&link.category)) {
        return Ok(page(EditPage {
            me: editor,
            action: format!("/community/pr-links/{id}/edit"),
            back: format!("/community#pr-link-{id}"),
            url_fixed: true,
            form,
            error: Some(msg.into()),
        }));
    }
    let edit = store::PrLinkEdit {
        url: link.url,
        title: form.title.trim().to_string(),
        category: form.category.clone(),
        tags: form.tags.trim().to_string(),
        author_github: form.author(),
    };
    store::update_pr_link(&mut conn, id, &edit, editor.id).await?;
    tracing::info!(by = %editor.github_login, id, "PR link edited");
    Ok(Redirect::to(&format!("/community#pr-link-{id}")).into_response())
}
