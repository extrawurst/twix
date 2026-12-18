//! The check-then-add submission flow.

use askama::Template;
use axum::{
    Form,
    extract::{Query, State},
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;

use crate::{
    AppError, AppState,
    auth::CanEdit,
    db, links,
    links::fetch,
    page,
    pages::view::{self, Record, issue_label, item_link},
    store::{self, Seen},
    twir::CATEGORIES,
};

const BAD_URL: &str = "That is not a valid http(s) URL.";

#[derive(Deserialize, Default)]
pub struct SubmitForm {
    #[serde(default)]
    pub(super) url: String,
    #[serde(default)]
    pub(super) title: String,
    #[serde(default)]
    pub(super) category: String,
    #[serde(default)]
    pub(super) tags: String,
    #[serde(default)]
    pub(super) author: String,
    /// Set when the editor confirmed adding a link that was published before.
    pub(super) force: Option<String>,
}

impl SubmitForm {
    /// The author's handle without "@", lowercased; None if left empty.
    pub(super) fn author(&self) -> Option<String> {
        let a = self.author.trim().trim_start_matches('@').to_lowercase();
        (!a.is_empty()).then_some(a)
    }

    /// The parsed link, or why the form can't be saved. `legacy` is an extra allowed category.
    pub(super) fn validate(&self, legacy: Option<&str>) -> Result<links::Link, &'static str> {
        let link = links::parse(&self.url).ok_or(BAD_URL)?;
        if !CATEGORIES.contains(&self.category.as_str()) && legacy != Some(self.category.as_str()) {
            return Err("Pick a category.");
        }
        if self.title.trim().is_empty() {
            return Err("A title is required.");
        }
        if [&self.title, &self.tags, &self.author]
            .iter()
            .any(|s| !view::storable(s))
        {
            return Err("Remove the control characters from the form.");
        }
        Ok(link)
    }
}

struct SeenView {
    issue: String,
    url: String,
    category: String,
    title: String,
    denied: bool,
}

/// Result of checking a URL, rendered on its own for the live check and inside the page
/// for the no-JS flow.
#[derive(Template)]
#[template(path = "check.html")]
struct CheckFragment {
    form: SubmitForm,
    original: String,
    redirected: bool,
    fetch_error: Option<String>,
    in_draft: Option<SeenView>,
    earlier: Vec<SeenView>,
    /// Closed this-week-in-rust PRs that proposed the link before.
    rejections: Vec<store::Rejection>,
    /// Open PRs that already propose the link.
    open_prs: Vec<store::OpenPrRef>,
    domain: String,
    domain_record: Record,
    author_record: Option<Record>,
    suggestion: String,
    no_draft: bool,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "submit.html")]
struct SubmitPage {
    me: db::User,
    url: String,
    error: Option<String>,
    check_html: Option<String>,
}

#[derive(Deserialize)]
pub struct CheckQuery {
    #[serde(default)]
    url: String,
}

fn seen_view(s: &Seen, draft_id: Option<i32>) -> SeenView {
    SeenView {
        issue: if s.published {
            issue_label(s.number, s.date)
        } else {
            format!("draft {}", issue_label(s.number, s.date))
        },
        url: item_link(s.issue_id, s.item_id, draft_id),
        category: s.category.clone(),
        title: s.title.clone(),
        denied: s.denied,
    }
}

/// Resolves the link and gathers duplicates, track record and a category suggestion; None if
/// the URL doesn't parse. Values the editor already entered in `prev` win over fetched ones.
async fn check(state: &AppState, prev: SubmitForm) -> Result<Option<CheckFragment>, AppError> {
    let Some(input) = links::parse(&prev.url) else {
        return Ok(None);
    };
    let fetched = fetch::fetch(&state.link_client, &input.url).await;
    let resolved = fetched
        .final_url
        .as_deref()
        .and_then(links::parse)
        .unwrap_or_else(|| input.clone());

    let mut conn = state.pool.get().await?;
    let draft = store::current_draft(&mut conn).await?;
    let draft_id = draft.as_ref().map(|d| d.id);
    let mut keys = vec![input.key.clone()];
    if resolved.key != input.key {
        keys.push(resolved.key.clone());
    }
    let seen = store::find_by_keys(&mut conn, &keys).await?;
    let rejections = store::rejections(&mut conn, &keys).await?;
    let mut open_prs = Vec::new();
    for k in &keys {
        open_prs.extend(store::open_prs_for_key(&mut conn, k).await?);
    }
    let in_draft = seen
        .iter()
        .find(|s| Some(s.issue_id) == draft_id)
        .map(|s| seen_view(s, draft_id));
    let earlier = seen
        .iter()
        .filter(|s| Some(s.issue_id) != draft_id)
        .map(|s| seen_view(s, draft_id))
        .collect();

    let author = prev.author().or_else(|| resolved.author_guess.clone());
    let title = match prev.title.trim() {
        "" => fetched.title.clone().unwrap_or_default(),
        t => t.to_string(),
    };
    let (domain_record, author_record) =
        view::records(&mut conn, &resolved.domain, author.as_deref(), 0).await?;
    let suggestion = links::suggest::suggest(
        &mut conn,
        author.as_deref(),
        &resolved.domain,
        &title,
        &resolved.url,
    )
    .await?;
    let category = if CATEGORIES.contains(&prev.category.as_str()) {
        prev.category
    } else {
        suggestion.category.to_string()
    };

    Ok(Some(CheckFragment {
        original: input.url.clone(),
        redirected: resolved.key != input.key,
        fetch_error: fetched.error,
        in_draft,
        earlier,
        rejections,
        open_prs,
        domain_record,
        domain: resolved.domain,
        author_record,
        suggestion: format!("{} ({})", suggestion.category, suggestion.reason),
        no_draft: draft.is_none(),
        error: None,
        form: SubmitForm {
            url: resolved.url,
            title,
            category,
            tags: prev.tags,
            author: author.unwrap_or_default(),
            force: None,
        },
    }))
}

/// Full page; with `?url=` it already contains the check (the no-JS path).
pub async fn submit_form(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Query(q): Query<CheckQuery>,
) -> Result<Response, AppError> {
    let mut p = SubmitPage {
        me: editor,
        url: q.url.clone(),
        error: None,
        check_html: None,
    };
    if !q.url.trim().is_empty() {
        let form = SubmitForm {
            url: q.url,
            ..Default::default()
        };
        match check(&state, form).await? {
            Some(fragment) => p.check_html = Some(fragment.render()?),
            None => p.error = Some(BAD_URL.into()),
        }
    }
    Ok(page(p))
}

/// The live check: just the fragment, swapped in by static/app.js.
pub async fn submit_check(
    State(state): State<AppState>,
    CanEdit(_): CanEdit,
    Query(q): Query<CheckQuery>,
) -> Result<Response, AppError> {
    let form = SubmitForm {
        url: q.url,
        ..Default::default()
    };
    let html = match check(&state, form).await? {
        Some(fragment) => fragment.render()?,
        None => format!("<p class=\"notice error\">{BAD_URL}</p>"),
    };
    Ok(axum::response::Html(html).into_response())
}

pub async fn submit_create(
    State(state): State<AppState>,
    CanEdit(editor): CanEdit,
    Form(form): Form<SubmitForm>,
) -> Result<Response, AppError> {
    // Validation failures re-render the page with the editor's input kept.
    let invalid = async |form: SubmitForm, msg: &str| -> Result<Response, AppError> {
        let url = form.url.clone();
        let check_html = match check(&state, form).await? {
            Some(mut fragment) => {
                fragment.error = Some(msg.into());
                Some(fragment.render()?)
            }
            None => None,
        };
        Ok(page(SubmitPage {
            me: editor.clone(),
            url,
            error: check_html.is_none().then(|| msg.to_string()),
            check_html,
        }))
    };

    let link = match form.validate(None) {
        Ok(link) => link,
        Err(msg) => return invalid(form, msg).await,
    };
    let mut conn = state.pool.get().await?;
    let Some(draft) = store::current_draft(&mut conn).await? else {
        return invalid(form, "There is no draft issue yet. Run the import first.").await;
    };
    // Re-checked here: the check may be stale, or skipped entirely.
    let seen = store::find_by_keys(&mut conn, std::slice::from_ref(&link.key)).await?;
    if seen.iter().any(|s| s.issue_id == draft.id) {
        return invalid(form, "This link is already in the draft.").await;
    }
    if !seen.is_empty() && form.force.is_none() {
        return invalid(
            form,
            "This link was published before. Tick “add anyway” to add it again.",
        )
        .await;
    }

    let new = store::NewItem {
        issue_id: draft.id,
        url: link.url,
        source_key: Some(link.key.clone()),
        url_key: link.key,
        domain: link.domain,
        title: form.title.trim().to_string(),
        tags: form.tags.trim().to_string(),
        author_github: form.author(),
        category: form.category.clone(),
        submitted_by: Some(editor.id),
    };
    let id = match store::insert_item(&mut conn, &new).await {
        Ok(id) => id,
        // Lost a race with someone adding the same link.
        Err(e) if store::is_unique_violation(&e) => {
            return invalid(form, "This link is already in the draft.").await;
        }
        Err(e) => return Err(e.into()),
    };
    tracing::info!(by = %editor.github_login, id, "link submitted");
    Ok(Redirect::to(&format!("/community#item-{id}")).into_response())
}
