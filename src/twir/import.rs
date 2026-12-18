//! Imports issues from the TWIR repo: published ones as history, the draft as the current issue.
//! Published files we already have are skipped, so re-runs are cheap.
//!
//! Never deletes or overwrites links, so submitters, votes and edits survive a re-import. Links
//! missing from a published issue's markdown get flagged dropped: git is the source of truth.

use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use diesel_async::AsyncConnection;
use futures_util::{StreamExt, stream};
use serde::Deserialize;

use crate::{AppState, github, job, links, store};

/// Starts an import unless one is already running.
pub fn spawn(state: AppState) {
    let status = state.import.clone();
    job::spawn(&status, "Import", async move { run(&state, false).await });
}

/// What a run did, and whether every file could be fetched.
struct Imported {
    summary: String,
    complete: bool,
}

#[derive(Deserialize)]
struct Entry {
    name: String,
    download_url: Option<String>,
}

static RUN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// After an import where a file didn't load: when to try again. Hourly, not every sync, so a
/// file that keeps failing doesn't keep the database awake.
static RETRY_AT: Mutex<Option<DateTime<Utc>>> = Mutex::new(None);

/// ETag of the last draft/ listing seen. The folder changes when an issue is published, the next
/// draft starts, or links land in the draft.
static DRAFT_ETAG: Mutex<Option<String>> = Mutex::new(None);

/// Imports when the repo's draft/ folder changed since the last check. An unchanged answer (304)
/// costs no rate limit and doesn't touch the database. The first check after a start imports.
pub async fn import_if_draft_changed(state: &AppState) -> Result<Option<String>> {
    let retry_due = RETRY_AT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some_and(|at| Utc::now() >= at);
    // A due retry asks without the ETag, so the unchanged folder still imports.
    let known = DRAFT_ETAG
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .filter(|_| !retry_due);
    let url = format!("{}/contents/draft", github::repo_api());
    let Some((_, etag)) = github::get_if_changed(state, &url, known.as_deref())
        .await
        .context("listing draft/")?
    else {
        return Ok(None);
    };
    let Imported { summary, complete } = import(state, false)
        .await
        .inspect_err(|_| crate::metrics::draft_import(false))?;
    // Saved either way: a failed import (Err above) is retried next sync, a file that didn't load
    // at RETRY_AT.
    *DRAFT_ETAG.lock().unwrap_or_else(PoisonError::into_inner) = etag;
    *RETRY_AT.lock().unwrap_or_else(PoisonError::into_inner) = if complete {
        None
    } else {
        tracing::warn!("a draft/ or content/ file didn't load; retrying the import in an hour");
        Some(Utc::now() + chrono::Duration::hours(1))
    };
    crate::metrics::draft_import(complete);
    Ok(Some(summary))
}

#[allow(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "the repo names issue files *.md"
)]
async fn list(state: &AppState, dir: &str) -> Result<Vec<Entry>> {
    let entries: Vec<Entry> =
        github::json(state, &format!("{}/contents/{dir}", github::repo_api()))
            .await
            .with_context(|| format!("listing {dir}/"))?;
    Ok(entries
        .into_iter()
        .filter(|e| e.name.ends_with(".md") && e.download_url.is_some())
        .collect())
}

/// `full` re-fetches already imported published issues too (still additive).
pub async fn run(state: &AppState, full: bool) -> Result<String> {
    Ok(import(state, full).await?.summary)
}

async fn import(state: &AppState, full: bool) -> Result<Imported> {
    // Button, background sync and CLI may overlap; one run at a time keeps writes ordered.
    let _running = RUN_LOCK.lock().await;
    let content = list(state, "content").await?;
    let drafts = list(state, "draft").await?;

    let done = if full {
        Default::default()
    } else {
        store::published_files(&mut *state.pool.get().await?).await?
    };
    let published: std::collections::HashSet<_> = content.iter().map(|e| e.name.clone()).collect();
    // Published first, so the draft's links already have history to be checked against.
    let jobs: Vec<(Entry, bool)> = content
        .into_iter()
        .filter(|e| !done.contains(&e.name))
        .map(|e| (e, true))
        .chain(
            drafts
                .into_iter()
                .filter(|e| !published.contains(&e.name))
                .map(|e| (e, false)),
        )
        .collect();

    let fetched: Vec<_> = stream::iter(jobs)
        .map(|(entry, is_published)| async move {
            let text = async {
                state
                    .http
                    .get(entry.download_url.as_deref().unwrap_or_default())
                    .send()
                    .await?
                    .error_for_status()?
                    .text()
                    .await
            }
            .await;
            (entry.name, is_published, text)
        })
        .buffered(8)
        .collect()
        .await;

    let mut conn = state.pool.get().await?;
    let (mut issues, mut items, mut dropped, mut failed) = (0, 0, 0, Vec::new());
    // A file without a date fails every time: only fetches are worth a retry.
    let mut complete = true;
    for (name, is_published, text) in fetched {
        let text = match text {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(file = %name, error = %e, "fetch failed");
                failed.push(name);
                complete = false;
                continue;
            }
        };
        let parsed = crate::twir::parse(&text);
        let Some(date) = parsed.date.or_else(|| date_from_name(&name)) else {
            failed.push(name);
            continue;
        };
        // One transaction, so a failure can't leave a published issue with missing links that
        // later runs skip as already imported.
        let (added, gone) = conn
            .transaction::<_, anyhow::Error, _>(async |conn| {
                let issue_id =
                    store::upsert_issue(conn, &name, parsed.number, date, is_published).await?;
                let new: Vec<_> = parsed
                    .items
                    .into_iter()
                    .filter_map(|item| {
                        let link = links::parse(&item.url)?;
                        Some(store::NewItem {
                            issue_id,
                            url: link.url,
                            source_key: Some(link.key.clone()),
                            url_key: link.key,
                            domain: link.domain,
                            title: item.title,
                            category: item.category,
                            tags: item.tags,
                            author_github: link.author_guess,
                            submitted_by: None,
                        })
                    })
                    .collect();
                let added = store::insert_items(conn, &new).await?;
                // Git is the source of truth: an empty parse (format change) must not drop everything.
                let mut gone = 0;
                if is_published && !new.is_empty() {
                    let kept: Vec<String> = new.iter().map(|n| n.url_key.clone()).collect();
                    gone = store::mark_dropped(conn, issue_id, &kept).await?;
                }
                Ok((added, gone))
            })
            .await?;
        items += added;
        dropped += gone;
        issues += 1;
    }

    // Every run, not only the one that publishes: the next draft may only appear later.
    let carried = store::carry_late_links(&mut conn).await?;
    let mut summary = format!("Imported {issues} issues with {items} new links.");
    if dropped > 0 {
        summary.push_str(&format!(" {dropped} links not in their published issue."));
    }
    if carried > 0 {
        summary.push_str(&format!(
            " {carried} links submitted after the section PR moved to the next draft."
        ));
    }
    if !failed.is_empty() {
        summary.push_str(&format!(" Failed: {}.", failed.join(", ")));
    }
    Ok(Imported { summary, complete })
}

fn date_from_name(name: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(name.get(..10)?, "%Y-%m-%d").ok()
}
