//! Links proposed by open this-week-in-rust PRs, synced into `pr_links` so editors can vote on
//! them before the PR is merged or closed. No token needed: one REST call lists the open PRs and
//! git supplies their diffs. We only touch the DB when something changed, so Neon can scale to zero.

use std::{
    collections::HashSet,
    path::Path,
    sync::{Mutex, PoisonError},
    time::Duration,
};

use anyhow::Result;
use chrono::{DateTime, Utc};

use crate::{
    AppState, github, links, metrics,
    prs::{history, section_pr},
    store::{self, PrState},
    twir::{self, git, import},
};

pub const INTERVAL: Duration = Duration::from_mins(10);
const MAX_LINKS_PER_PR: usize = 50;
const MAX_STATE_CHECKS: usize = 20;
const OPEN_PR_PAGE: usize = 100;

/// Draft page visits refresh data older than this. Without a token even unchanged (304) answers
/// count against GitHub's 60 requests/hour, so visits then refresh no more often than the loop.
fn stale_after() -> Duration {
    if github::token().is_some() {
        Duration::from_mins(1)
    } else {
        INTERVAL
    }
}

/// In memory only: a restart starts cold and does one full sync.
#[derive(Default)]
pub struct OpenPrs {
    /// Held while a sync runs, so the timer and page visits never overlap.
    cache: tokio::sync::Mutex<Cache>,
    /// Last time GitHub was asked, changed or not.
    checked: Mutex<Option<DateTime<Utc>>>,
    /// Open editorial PRs, as of the last time each was read.
    editorial: Mutex<Vec<EditorialPr>>,
}

impl OpenPrs {
    pub fn checked(&self) -> Option<DateTime<Utc>> {
        *self.checked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// An open editorial PR adding links to the draft `file`, if any.
    pub fn editorial_for(&self, file: &str) -> Option<EditorialPr> {
        self.editorial
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|e| e.files.iter().any(|f| f == file))
            .cloned()
    }
}

/// An editor's own community PR made on GitHub, not here: by someone who merged a community PR
/// before or is an active editor here, adding more than one link. It locks voting like a section
/// PR, and its links aren't contributor proposals.
#[derive(Clone, Debug)]
pub struct EditorialPr {
    pub number: i32,
    pub author: String,
    pub url: String,
    /// Draft files it adds links to.
    pub files: Vec<String>,
}

/// This many links or more from an editor make their PR an editorial one.
const EDITORIAL_MIN_LINKS: usize = 2;

#[derive(Default)]
struct Cache {
    etag: Option<String>,
    /// (number, head commit, title) of the open PRs at the last database sync. A failure leaves
    /// an entry no list matches, so the next sync retries it, also once that PR has left.
    seen: Option<Vec<(i32, String, String)>>,
    /// The editors and community headings those PRs were read with: when either changes, every
    /// PR is read again.
    read_with: Option<(Vec<String>, Vec<String>)>,
    /// When to ask the DB again whether a PR scan is owed: `None` at start and after the open
    /// PRs changed (a section PR merging leaves the list). An idle server lets Neon sleep.
    scan_check: Option<ScanCheck>,
}

#[derive(Clone, Copy)]
enum ScanCheck {
    /// Nothing owed.
    Settled,
    /// A failed scan waits for its retry.
    At(DateTime<Utc>),
}

/// A section PR branch in the repo itself, e.g. one whose recording here failed. Only people
/// with push access can make those, so contributors can't hide a PR this way.
fn is_section_branch(head: &github::Head) -> bool {
    head.branch.starts_with(section_pr::BRANCH_PREFIX)
        && head
            .repo
            .as_ref()
            .is_some_and(|r| r.full_name == github::repo())
}

/// Syncs every `INTERVAL` for as long as the server runs.
pub fn spawn_loop(state: AppState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(INTERVAL);
        loop {
            tick.tick().await;
            github::check_token(&state.http, github::API).await;
            // A panic in one sync must not end the loop.
            let state = state.clone();
            if let Err(e) = tokio::spawn(async move { sync_logged(&state, "timer").await }).await {
                tracing::error!(error = %e, "open PR sync crashed");
            }
        }
    });
}

/// Starts a sync in the background when the last one is older than `stale_after()`; the page
/// that triggered it renders right away with what's stored.
pub fn refresh_if_stale(state: &AppState) {
    let stale = state
        .open_prs
        .checked()
        .is_none_or(|t| (Utc::now() - t).to_std().unwrap_or_default() > stale_after());
    if !stale || state.open_prs.cache.try_lock().is_err() {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move { sync_logged(&state, "page visit").await });
}

async fn sync_logged(state: &AppState, trigger: &str) {
    log_sync(state, trigger, sync(state).await).await;
}

/// For the refresh button: waits for a sync that's already running, then syncs, so the page
/// shows what GitHub has now.
pub async fn sync_now(state: &AppState) {
    let state = state.clone();
    // Its own task, so a request that's dropped can't stop the sync halfway.
    let task = tokio::spawn(async move {
        let result = {
            let mut cache = state.open_prs.cache.lock().await;
            sync_locked(&state, &mut cache).await
        };
        log_sync(&state, "refresh", result).await;
    });
    if let Err(e) = task.await {
        tracing::error!(error = %e, "open PR sync crashed");
    }
}

async fn log_sync(state: &AppState, trigger: &str, result: Result<String>) {
    match result {
        Ok(summary) => tracing::info!(%summary, trigger, "open PR sync"),
        Err(e) => {
            metrics::sync("failed");
            tracing::warn!(error = ?e, trigger, "open PR sync failed");
            // An expired token fails every sync; find out now, not at the next tick.
            github::check_token(&state.http, github::API).await;
        }
    }
}

pub async fn sync(state: &AppState) -> Result<String> {
    let Ok(mut cache) = state.open_prs.cache.try_lock() else {
        return Ok("A sync is already running.".into());
    };
    sync_locked(state, &mut cache).await
}

async fn sync_locked(state: &AppState, cache: &mut Cache) -> Result<String> {
    // Before the early returns below: a scan owed since the start, or retried after a failure,
    // mustn't wait for the open PRs to change.
    if let Err(e) = scan_if_due(state, cache).await {
        tracing::warn!(error = ?e, "due PR scan check failed");
    }
    // A published issue or a new draft switches the draft page; failures mustn't block the PRs.
    let imported = match import::import_if_draft_changed(state).await {
        Ok(Some(summary)) => {
            tracing::info!(%summary, "draft/ changed, imported");
            true
        }
        Ok(None) => false,
        Err(e) => {
            tracing::warn!(error = ?e, "draft/ check failed");
            false
        }
    };
    // A 304 for an unchanged list doesn't count against GitHub's rate limit.
    let url = format!(
        "{}/pulls?state=open&per_page={OPEN_PR_PAGE}",
        github::repo_api()
    );
    let list = github::get_if_changed(state, &url, cache.etag.as_deref()).await?;
    *state
        .open_prs
        .checked
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(Utc::now());
    let Some((res, etag)) = list else {
        metrics::sync("unchanged");
        return Ok("Open PRs unchanged.".into());
    };
    let prs: Vec<github::Pr> = res.json().await?;
    // We read one page only; historically the repo has far fewer open PRs.
    if prs.len() >= OPEN_PR_PAGE {
        tracing::error!(
            count = prs.len(),
            "a full page of open PRs: older ones beyond it are not synced"
        );
    }
    let mut seen: Vec<_> = prs
        .iter()
        .map(|p| (p.number, p.head.sha.clone(), p.title.clone()))
        .collect();
    seen.sort();
    if cache.seen.as_ref() == Some(&seen) {
        cache.etag = etag;
        metrics::sync("unchanged");
        return Ok("Open PRs unchanged.".into());
    }
    cache.scan_check = None;
    let open: HashSet<i32> = prs.iter().map(|p| p.number).collect();
    let sections = history::community_sections(state).await?;

    let mut conn = state.pool.get().await?;
    let mut section = store::section_pr_numbers(&mut conn).await?;
    let adopted = adopt_fork_section_prs(&mut conn, &prs, &section).await?;
    section.extend(adopted);
    let editors = store::editor_logins(&mut conn).await?;
    let read_with = (sorted(&editors), sorted(&sections));
    // Only new or changed PRs get their links re-read; a cold cache reads them all.
    let seen_before = cache
        .seen
        .as_deref()
        .filter(|_| cache.read_with.as_ref() == Some(&read_with));
    let changed = changed_prs(&prs, seen_before);

    // Kept between runs, so later fetches only transfer what changed.
    let dir = std::env::temp_dir().join("twix-open-prs");
    if !changed.is_empty()
        && let Err(e) = fetch(&dir, &changed).await
    {
        // A killed fetch can leave lock files behind; start fresh next time.
        let _ = tokio::fs::remove_dir_all(&dir).await;
        return Err(e);
    }
    let (mut read, mut proposed, mut failed) = (0, 0, HashSet::new());
    let mut editorial = keep_editorial(&state.open_prs, &open, &changed);
    // One bad PR mustn't block the others; a failed one stays out of the cache, so it's retried.
    // Section PRs aren't contributors' PRs: the draft page shows them on their own.
    for pr in changed.iter().filter(|p| {
        !section.contains(&p.number)
            && !is_section_branch(&p.head)
            && !is_editors_fork_section(p, &editors)
    }) {
        read += 1;
        match sync_pr(&mut conn, &dir, &sections, &editors, pr).await {
            Ok(Synced::Links(n)) => proposed += n,
            Ok(Synced::Editorial(e)) => editorial.push(e),
            Err(e) => {
                tracing::warn!(error = ?e, pr = pr.number, "open PR sync failed for one PR");
                failed.insert(pr.number);
            }
        }
    }

    let editorial_count = editorial.len();
    *state
        .open_prs
        .editorial
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = editorial;
    let left = record_left(state, &mut conn, &open).await?;
    let (section_failed, section_merged) = sync_section_states(state, &mut conn, &open).await?;
    // The import above ran before the merge was stored: if the issue is out already, it moved nothing.
    if section_merged {
        let carried = store::carry_late_links(&mut conn).await?;
        if carried > 0 {
            tracing::info!(carried, "late links moved to the next draft");
        }
    }
    // Not tied to one open PR: only a full sync retries them.
    let others_failed = left.failed + section_failed;
    drop(conn);
    if section_merged {
        if github::token().is_none() {
            tracing::warn!("section PR merged but no usable GITHUB_TOKEN: run the PR scan");
        }
        if let Err(e) = scan_if_due(state, cache).await {
            tracing::warn!(error = ?e, "due PR scan check failed");
        }
    }

    // A merge put the links in the repo's draft: import them so their votes can move over.
    if left.merged > 0 && !imported {
        import::run(state, false).await?;
    }
    let mut conn = state.pool.get().await?;
    let carried = store::carry_pr_votes(&mut conn).await?;
    // Only now: a failed sync is retried next time instead of looking unchanged.
    let failed_count = failed.len() + others_failed;
    if failed_count == 0 {
        cache.etag = etag;
    }
    let mut next: Vec<_> = seen
        .into_iter()
        .map(|e| {
            if failed.contains(&e.0) {
                unmatchable(e.0)
            } else {
                e
            }
        })
        .collect();
    if others_failed > 0 {
        // No PR 0: the next sync goes on, but re-reads nothing that's unchanged.
        next.push(unmatchable(0));
    }
    cache.seen = Some(next);
    cache.read_with = Some(read_with);

    let mut summary = format!(
        "{read} of {} open PRs read, with {proposed} community links; {editorial_count} editorial; \
         {} merged, {} closed since the last sync; {carried} votes carried over.",
        prs.len(),
        left.merged,
        left.closed
    );
    let failed = failed_count;
    if failed == 0 {
        metrics::sync("synced");
    } else {
        metrics::sync("incomplete");
        summary.push_str(&format!(" {failed} PRs failed; see logs."));
        // Failed PRs aren't cached, so every tick reads them again and Neon never sleeps.
        tracing::warn!(
            failed,
            "open PR sync incomplete: retried next time, keeping the DB awake"
        );
    }
    Ok(summary)
}

/// A section branch in an editor's fork, opened by them, but not (or not yet) recorded, e.g.
/// after they pushed to it themselves. Its links are the section's, not a contributor's.
fn is_editors_fork_section(pr: &github::Pr, editors: &HashSet<String>) -> bool {
    fork_section_candidate(pr).is_some_and(|(_, owner, _)| editors.contains(&owner.to_lowercase()))
}

/// An open PR that may be a section PR an editor opened from their fork: a section branch in
/// someone's fork, opened by that fork's owner (anyone could open a PR from that branch).
/// Returns (fork, owner, issue number).
fn fork_section_candidate(pr: &github::Pr) -> Option<(&str, &str, i32)> {
    let fork = pr.head.repo.as_ref()?.full_name.as_str();
    if fork.eq_ignore_ascii_case(github::repo()) {
        return None;
    }
    let issue = pr
        .head
        .branch
        .strip_prefix(section_pr::BRANCH_PREFIX)?
        .parse::<i32>()
        .ok()?;
    let owner = fork.split_once('/')?.0;
    let author = pr.user.as_ref()?.login.as_str();
    author
        .eq_ignore_ascii_case(owner)
        .then_some((fork, owner, issue))
}

/// Section PRs editors opened on GitHub from the branch twix pushed to their fork: recorded
/// once their head is the commit pushed from here, so nobody else's PR can pass for one.
async fn adopt_fork_section_prs(
    conn: &mut store::Conn,
    prs: &[github::Pr],
    recorded: &HashSet<i32>,
) -> Result<Vec<i32>> {
    let mut adopted = Vec::new();
    for pr in prs {
        let Some((fork, owner, issue)) = fork_section_candidate(pr) else {
            continue;
        };
        if recorded.contains(&pr.number) {
            continue;
        }
        let key = section_pr::head_key(fork, &pr.head.branch);
        if store::app_state_get(conn, &key).await?.as_deref() != Some(pr.head.sha.as_str()) {
            continue;
        }
        let taken_at = store::app_state_get(conn, &section_pr::taken_key(fork, &pr.head.branch))
            .await?
            .and_then(|saved| section_pr::taken_at(&saved, &pr.head.sha));
        if store::adopt_fork_section_pr(
            conn,
            pr.number,
            &pr.head.branch,
            &pr.head.sha,
            owner,
            issue,
            taken_at,
        )
        .await?
        {
            tracing::info!(pr = pr.number, %fork, "section PR from a fork recorded");
            adopted.push(pr.number);
        } else {
            tracing::warn!(pr = pr.number, %fork, "fork section PR not recorded: another is open, or unknown issue or editor");
        }
    }
    Ok(adopted)
}

/// Keeps `section_prs.state` in step with GitHub, so voting reopens when a section PR is
/// closed unmerged (and locks again if it's reopened). Returns how many lookups failed, and
/// whether a section PR merged.
async fn sync_section_states(
    state: &AppState,
    conn: &mut store::Conn,
    open: &HashSet<i32>,
) -> Result<(usize, bool)> {
    let (mut failed, mut merged) = (0, false);
    for (number, stored) in store::unmerged_section_prs(conn).await? {
        let now = if open.contains(&number) {
            PrState::Open
        } else if stored == PrState::Closed {
            continue;
        } else {
            // Not in the open list: ask, since it may also have been opened after the list.
            match github::json::<github::Pr>(
                state,
                &format!("{}/pulls/{number}", github::repo_api()),
            )
            .await
            {
                Ok(p) if p.merged_at.is_some() => PrState::Merged,
                Ok(p) if p.state != PrState::Closed => PrState::Open,
                Ok(_) => PrState::Closed,
                Err(e) if is_gone(&e) => PrState::Closed,
                Err(e) => {
                    tracing::warn!(error = ?e, pr = number, "section PR state lookup failed");
                    failed += 1;
                    continue;
                }
            }
        };
        if now != stored {
            tracing::info!(pr = number, state = %now, "section PR state changed");
            // Marked first: once stored as merged, the PR isn't looked at again.
            if now == PrState::Merged {
                history::mark_due(conn).await?;
                merged = true;
            }
            store::set_section_pr_state(conn, number, now).await?;
        }
    }
    Ok((failed, merged))
}

/// The PR history credits a merged section PR's links to its author: scans with the server token
/// until one that started after the merge succeeds.
async fn scan_if_due(state: &AppState, cache: &mut Cache) -> Result<()> {
    let waiting = match cache.scan_check {
        Some(ScanCheck::Settled) => true,
        Some(ScanCheck::At(at)) => Utc::now() < at,
        None => false,
    };
    if github::token().is_none() || waiting {
        return Ok(());
    }
    let mut conn = state.pool.get().await?;
    cache.scan_check = match history::scan_due(&mut conn).await? {
        history::Due::No => Some(ScanCheck::Settled),
        history::Due::Later(at) => Some(ScanCheck::At(at)),
        // A scan that fails is retried in an hour; one already running is asked about next time.
        history::Due::Now => {
            if history::spawn(state.clone(), None, "open PR sync") {
                history::mark_tried(&mut conn).await?;
            }
            None
        }
    };
    Ok(())
}

/// How the PRs that left the open list ended.
#[derive(Default)]
struct Left {
    merged: usize,
    closed: usize,
    /// Lookups or stores that failed.
    failed: usize,
}

/// Stores whether PRs that are no longer in `open` were merged or closed.
async fn record_left(
    state: &AppState,
    conn: &mut store::Conn,
    open: &HashSet<i32>,
) -> Result<Left> {
    let mut left = Left::default();
    let gone: Vec<i32> = store::open_pr_numbers(conn)
        .await?
        .into_iter()
        .filter(|n| !open.contains(n))
        .collect();
    // One API call each; capped so a long open list can't burn the hourly rate limit.
    for number in gone.into_iter().take(MAX_STATE_CHECKS) {
        let pr = match github::json::<github::Pr>(
            state,
            &format!("{}/pulls/{number}", github::repo_api()),
        )
        .await
        {
            Ok(pr) => Some(pr),
            // Deleted or hidden PRs answer 404/410: they can't be merged anymore.
            Err(e) if is_gone(&e) => None,
            Err(e) => {
                tracing::warn!(error = ?e, pr = number, "PR state lookup failed");
                left.failed += 1;
                continue;
            }
        };
        let state_name = match &pr {
            Some(p) if p.merged_at.is_some() => {
                left.merged += 1;
                PrState::Merged
            }
            // Still open, just past the first page of the open list.
            Some(p) if p.state != PrState::Closed => continue,
            _ => {
                left.closed += 1;
                PrState::Closed
            }
        };
        if let Err(e) = store::set_pr_state(conn, number, state_name).await {
            tracing::warn!(error = ?e, pr = number, "storing PR state failed");
            left.failed += 1;
        }
    }
    Ok(left)
}

fn is_gone(e: &anyhow::Error) -> bool {
    e.downcast_ref::<reqwest::Error>()
        .and_then(reqwest::Error::status)
        .is_some_and(|s| s == reqwest::StatusCode::NOT_FOUND || s == reqwest::StatusCode::GONE)
}

/// Stores the links one open PR adds; returns how many.
enum Synced {
    /// Contributor links stored for voting.
    Links(usize),
    Editorial(EditorialPr),
}

async fn sync_pr(
    conn: &mut store::Conn,
    dir: &Path,
    sections: &HashSet<String>,
    editors: &HashSet<String>,
    pr: &github::Pr,
) -> Result<Synced> {
    let oids = git::git_output(
        dir,
        &["rev-list", &format!("main..refs/pull/{}", pr.number)],
    )
    .await?;
    let oids: Vec<&str> = oids.lines().collect();
    let mut added = git::added_links(dir, &oids, sections, false).await?;
    let author = pr.author().to_lowercase();
    let mut keys = HashSet::new();
    let mut rows = Vec::new();
    // Oldest commit first (rev-list lists newest first), so a link keeps the commit that added it.
    let by_commit = oids
        .iter()
        .rev()
        .filter_map(|oid| Some((*oid, added.remove(*oid)?.0)))
        .flat_map(|(oid, links)| links.into_iter().map(move |l| (oid, l)));
    // Anyone can open a PR; a huge one shouldn't flood the draft page and the database.
    for (oid, l) in by_commit.take(MAX_LINKS_PER_PR) {
        let Some(link) = links::parse(&l.url) else {
            continue;
        };
        if !keys.insert(link.key.clone()) {
            continue;
        }
        rows.push(store::NewPrLink {
            pr_number: pr.number,
            pr_title: pr.title.clone(),
            pr_author: author.clone(),
            pr_created_at: pr.created_at,
            url: link.url,
            url_key: link.key,
            domain: link.domain,
            title: l.title,
            category: twir::category(&l.section),
            tags: l.tags,
            author_github: link.author_guess,
            draft_file: Some(l.file),
            commit_oid: Some(oid.to_string()),
        });
    }
    if rows.len() >= EDITORIAL_MIN_LINKS && editors.contains(&author) {
        store::drop_pr_links(conn, pr.number).await?;
        let mut files: Vec<String> = rows.iter().filter_map(|r| r.draft_file.clone()).collect();
        files.sort();
        files.dedup();
        return Ok(Synced::Editorial(EditorialPr {
            number: pr.number,
            author,
            url: pr.html_url.clone(),
            files,
        }));
    }
    store::upsert_pr_links(conn, &rows).await?;
    store::prune_pr_links(conn, pr.number, &keys.into_iter().collect::<Vec<_>>()).await?;
    Ok(Synced::Links(rows.len()))
}

fn unmatchable(number: i32) -> (i32, String, String) {
    (number, String::new(), String::new())
}

fn sorted(set: &HashSet<String>) -> Vec<String> {
    let mut v: Vec<String> = set.iter().cloned().collect();
    v.sort();
    v
}

/// Open PRs whose (number, head, title) isn't in `seen`: all of them when nothing is cached.
fn changed_prs<'a>(
    prs: &'a [github::Pr],
    seen: Option<&[(i32, String, String)]>,
) -> Vec<&'a github::Pr> {
    prs.iter()
        .filter(|p| {
            seen.is_none_or(|seen| {
                !seen.iter().any(|(n, sha, title)| {
                    *n == p.number && *sha == p.head.sha && *title == p.title
                })
            })
        })
        .collect()
}

/// Editorial PRs from the last sync that are still open and weren't re-read.
fn keep_editorial(
    open_prs: &OpenPrs,
    open: &HashSet<i32>,
    changed: &[&github::Pr],
) -> Vec<EditorialPr> {
    open_prs
        .editorial
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|e| open.contains(&e.number) && !changed.iter().any(|p| p.number == e.number))
        .cloned()
        .collect()
}

async fn fetch(dir: &Path, prs: &[&github::Pr]) -> Result<()> {
    if !dir.join("HEAD").exists() {
        git::init_bare(dir).await?;
    }
    let refs: Vec<String> = prs
        .iter()
        .map(|p| format!("+refs/pull/{0}/head:refs/pull/{0}", p.number))
        .collect();
    let url = git::repo_url();
    let mut args = vec![
        "fetch",
        "-q",
        "--no-tags",
        &url,
        "+refs/heads/main:refs/heads/main",
    ];
    args.extend(refs.iter().map(String::as_str));
    git::git(dir, &args).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_new_or_changed_prs_are_read_again() {
        let pr = |n, title: &str| {
            let mut v = github::mock::pr(n);
            v["title"] = title.into();
            serde_json::from_value::<github::Pr>(v).unwrap()
        };
        let prs = [pr(1, "Add a"), pr(2, "Add b"), pr(3, "Add c")];
        let numbers = |c: Vec<&github::Pr>| c.iter().map(|p| p.number).collect::<Vec<_>>();
        assert_eq!(numbers(changed_prs(&prs, None)), [1, 2, 3]);

        let sha = prs[0].head.sha.clone();
        let seen = [
            (1, sha.clone(), "Add a".to_string()),
            (2, sha.clone(), "Old title".to_string()),
            (3, "older".to_string(), "Add c".to_string()),
            (4, sha, "Gone".to_string()),
        ];
        assert_eq!(numbers(changed_prs(&prs, Some(&seen))), [2, 3]);
        // A failed read is retried even though nothing changed on GitHub.
        let failed = [
            (1, prs[0].head.sha.clone(), "Add a".to_string()),
            unmatchable(2),
        ];
        assert_eq!(numbers(changed_prs(&prs[..2], Some(&failed))), [2]);

        let state = OpenPrs::default();
        *state.editorial.lock().unwrap() = [1, 2, 4]
            .map(|number| EditorialPr {
                number,
                author: "ed".into(),
                url: String::new(),
                files: Vec::new(),
            })
            .to_vec();
        let open = HashSet::from([1, 2, 3]);
        let kept: Vec<_> = keep_editorial(&state, &open, &changed_prs(&prs, Some(&seen)))
            .iter()
            .map(|e| e.number)
            .collect();
        assert_eq!(kept, [1]);
    }

    fn from_fork(author: &str, fork: &str, branch: &str) -> github::Pr {
        let mut pr = github::mock::pr(7);
        pr["user"]["login"] = author.into();
        pr["head"]["ref"] = branch.into();
        pr["head"]["repo"] = serde_json::json!({ "full_name": fork });
        serde_json::from_value(pr).unwrap()
    }

    #[test]
    fn only_the_fork_owner_opening_a_section_branch_counts() {
        let fork = "Ed/this-week-in-rust";
        let mine = from_fork("ed", fork, "community-updates-682");
        assert_eq!(fork_section_candidate(&mine), Some((fork, "Ed", 682)));
        // Anyone can open a PR from someone else's fork branch.
        assert_eq!(
            fork_section_candidate(&from_fork("mallory", fork, "community-updates-682")),
            None
        );
        assert_eq!(
            fork_section_candidate(&from_fork("ed", fork, "patch-1")),
            None
        );
        assert_eq!(
            fork_section_candidate(&from_fork("ed", github::repo(), "community-updates-682")),
            None
        );
        assert_eq!(
            fork_section_candidate(&serde_json::from_value(github::mock::pr(7)).unwrap()),
            None
        );
    }
}
