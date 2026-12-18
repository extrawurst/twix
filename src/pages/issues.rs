//! Read-only archive: imported issues one year per page, and each issue's community links.

use askama::Template;
use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;

use crate::{
    AppError, AppState, auth::SignedIn, db, page, pages::view::published_url, store,
    twir::CATEGORIES,
};

struct Row {
    id: i32,
    label: String,
    date: String,
    links: i64,
    draft: bool,
}

struct YearTab {
    year: i32,
    active: bool,
}

#[derive(Template)]
#[template(path = "issues.html")]
struct ArchivePage {
    me: db::User,
    totals: store::ArchiveTotals,
    year: i32,
    years: Vec<YearTab>,
    issues: Vec<Row>,
}

fn label(number: Option<i32>) -> String {
    number.map_or_else(|| "Issue".into(), |n| format!("#{n}"))
}

#[derive(Deserialize)]
pub struct ArchiveQuery {
    year: Option<i32>,
}

/// One year per page (newest by default), so a visit loads ~52 issues, not the whole history.
pub async fn archive(
    State(state): State<AppState>,
    SignedIn(me): SignedIn,
    Query(q): Query<ArchiveQuery>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let years = store::issue_years(&mut conn).await?;
    let year = q
        .year
        .filter(|y| years.contains(y))
        .or(years.first().copied())
        .unwrap_or_default();
    let issues = store::issues_in_year(&mut conn, year)
        .await?
        .into_iter()
        .map(|i| Row {
            id: i.id,
            label: label(i.number),
            date: i.date.format("%b %-d").to_string(),
            links: i.links,
            draft: !i.published,
        })
        .collect();
    let totals = store::archive_totals(&mut conn).await?;
    Ok(page(ArchivePage {
        me,
        totals,
        year,
        years: years
            .into_iter()
            .map(|y| YearTab {
                year: y,
                active: y == year,
            })
            .collect(),
        issues,
    }))
}

struct Entry {
    item: store::IssueItem,
    /// The first editor to vote ✓ on it, else who merged it into the repo per the PR history.
    approver: Option<String>,
}

struct Group {
    name: String,
    items: Vec<Entry>,
}

struct Nav {
    id: i32,
    label: String,
}

#[derive(Template)]
#[template(path = "issue.html")]
struct IssuePage {
    me: db::User,
    title: String,
    date: String,
    /// Only for published issues: the live page on this-week-in-rust.org.
    live_url: Option<String>,
    groups: Vec<Group>,
    prev: Option<Nav>,
    next: Option<Nav>,
}

pub async fn show(
    State(state): State<AppState>,
    SignedIn(me): SignedIn,
    Path(id): Path<i32>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let Some(issue) = store::issue(&mut conn, id).await? else {
        return Ok(Redirect::to("/community/issues").into_response());
    };
    // The current draft has its own, editable page.
    if store::current_draft(&mut conn)
        .await?
        .is_some_and(|d| d.id == issue.id)
    {
        return Ok(Redirect::to("/community").into_response());
    }

    let mut groups: Vec<Group> = CATEGORIES
        .iter()
        .map(|c| Group {
            name: c.to_string(),
            items: Vec::new(),
        })
        .collect();
    let items = store::issue_items(&mut conn, issue.id).await?;
    let keys: Vec<String> = items.iter().map(|i| i.url_key.clone()).collect();
    let origins = store::pr_origins(&mut conn, &keys).await?;
    let ids: Vec<i32> = items.iter().map(|i| i.id).collect();
    let mut voted = store::vote_approvers(&mut conn, &ids).await?;
    for item in items {
        let approver = voted
            .remove(&item.id)
            .or_else(|| origins.get(&item.url_key).and_then(|o| o.approver.clone()));
        match groups.iter_mut().find(|g| g.name == item.category) {
            Some(g) => g.items.push(Entry { item, approver }),
            None => groups.push(Group {
                name: item.category.clone(),
                items: vec![Entry { item, approver }],
            }),
        }
    }
    groups.retain(|g| !g.items.is_empty());

    let (prev, next) = store::neighbours(&mut conn, issue.date).await?;
    let nav = |i: store::Issue| Nav {
        id: i.id,
        label: label(i.number),
    };
    Ok(page(IssuePage {
        me,
        title: match issue.number {
            Some(n) => format!("This Week in Rust #{n}"),
            None => "This Week in Rust".into(),
        },
        date: issue.date.format("%B %-d, %Y").to_string(),
        live_url: issue
            .number
            .filter(|_| issue.published)
            .map(|n| published_url(issue.date, n)),
        groups,
        prev: prev.map(nav),
        next: next.map(nav),
    }))
}
