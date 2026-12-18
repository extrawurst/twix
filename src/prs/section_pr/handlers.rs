//! The preview page and the start/finish handlers around `open`.

use askama::Template;
use axum::{
    Form,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use axum_extra::extract::PrivateCookieJar;
use serde::Deserialize;

use super::{
    open::{Opened, Refused, open, prepare},
    plan::{Merged, Skipped},
    snapshot::{Link, Snapshot, Target, head_key, load, taken_key, taken_value},
};
use crate::{
    AppError, AppState, auth,
    auth::CanEdit,
    db,
    github::{self, Auth, write},
    page,
    prs::write_job::{Claim, Done},
    store, twir,
};

// A guard: the target is picked from the same app check, so this means it changed meanwhile.
const NO_APP: &str = "The twix GitHub App can no longer write contents and pull requests on the \
                      repo. Preview the section PR again; the home page shows what's missing.";

const NOTHING: &str = "Nothing was written to GitHub.";

impl Refused {
    /// Why, for the preview; `outcome` adds what it means for GitHub after a run.
    fn reason(&self, number: i32) -> String {
        match self {
            Self::NoApp => NO_APP.into(),
            Self::NoAccess => format!(
                "Your GitHub account can't push to {} (that takes write access).",
                github::repo()
            ),
            Self::NoFork { fork, missing } => format!(
                "Until the twix GitHub App is installed on {0}, the section PR goes through your \
                 fork {fork}, which isn't ready: {1}. Fork {0} under your account (keep the \
                 name) and install the app on just that fork with contents: write, then press \
                 Check now on the home page.",
                github::repo(),
                missing.join(", ")
            ),
            Self::ForeignPr(n) => format!(
                "PR #{n} from your fork's branch was opened by someone else. Close it on GitHub, \
                 then try again."
            ),
            Self::OtherPrOpen(n) => format!(
                "Section PR #{n} is still open. Close it on GitHub first, or update it from \
                 where it was opened."
            ),
            Self::Lookup(e) => format!("Couldn't read from GitHub ({e})."),
            Self::NoSection => format!(
                "The draft file for issue {number} has no “Updates from Rust Community” section."
            ),
            Self::UnknownLinks(urls) => format!(
                "The draft file has links twix doesn't know: {}. Run an import first (Admin \
                 page), then try again.",
                urls.join(", ")
            ),
            Self::NothingToDo => "The draft file already matches the export.".into(),
            Self::BranchTaken(b) => format!(
                "The branch {b} already exists with commits that weren't pushed from here, \
                 e.g. a fix someone added to the PR. Merge or move those changes, or delete \
                 the branch, then try again."
            ),
            Self::Changed => "The draft changed since you previewed it. Have another look and \
                              try again."
                .into(),
            Self::Unsafe(why) => format!("Refused: {why}."),
            Self::Failed(e) => format!(
                "Writing to GitHub failed ({e}) before the branch moved, so GitHub shows no \
                 change. Try again."
            ),
            Self::PrFailed { error: e, .. } => format!(
                "The branch is updated, but opening the PR failed ({e}). Try again: the branch \
                 is rebuilt each time."
            ),
        }
    }

    fn outcome(&self, number: i32) -> String {
        match self {
            Self::Failed(_) | Self::PrFailed { .. } => self.reason(number),
            _ => format!("{} {NOTHING}", self.reason(number)),
        }
    }
}

pub(super) struct DiffLine {
    /// '+', '-', ' ', or '…' for skipped unchanged lines.
    pub(super) sign: char,
    pub(super) text: String,
}

/// Line diff of a and b, by longest common subsequence.
pub(super) fn diff(a: &[&str], b: &[&str]) -> Vec<DiffLine> {
    let (n, m) = (a.len(), b.len());
    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let line = |sign, text: &str| DiffLine {
        sign,
        text: text.trim_end_matches(['\n', '\r']).to_string(),
    };
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < n && j < m {
        if a[i] == b[j] {
            out.push(line(' ', a[i]));
            (i, j) = (i + 1, j + 1);
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            out.push(line('-', a[i]));
            i += 1;
        } else {
            out.push(line('+', b[j]));
            j += 1;
        }
    }
    out.extend(a[i..].iter().map(|l| line('-', l)));
    out.extend(b[j..].iter().map(|l| line('+', l)));
    out
}

/// Lines of unchanged context kept around each change.
const CONTEXT: usize = 3;

/// Keeps `CONTEXT` lines around changes; longer unchanged runs become one '…' line.
pub(super) fn around_changes(lines: Vec<DiffLine>) -> Vec<DiffLine> {
    let near = |i: usize| {
        let lo = i.saturating_sub(CONTEXT);
        let hi = (i + CONTEXT + 1).min(lines.len());
        lines[lo..hi].iter().any(|l| l.sign != ' ')
    };
    let keep: Vec<bool> = (0..lines.len()).map(near).collect();
    let mut out = Vec::new();
    let mut skipped = 0;
    for (l, keep) in lines.into_iter().zip(keep) {
        if keep {
            if skipped > 0 {
                out.push(gap(skipped));
                skipped = 0;
            }
            out.push(l);
        } else {
            skipped += 1;
        }
    }
    if skipped > 0 {
        out.push(gap(skipped));
    }
    out
}

fn gap(n: usize) -> DiffLine {
    DiffLine {
        sign: '…',
        text: format!("{n} unchanged line{}", if n == 1 { "" } else { "s" }),
    }
}

/// The community section's lines of a file.
fn section_lines(md: &str) -> Vec<&str> {
    let lines: Vec<&str> = md.split_inclusive('\n').collect();
    match twir::community_section(&lines) {
        Some(s) => lines[s.heading..s.end].to_vec(),
        None => Vec::new(),
    }
}

pub(super) struct Preview {
    /// The editor's fork the branch goes to, when not the TWIR repo.
    pub(super) fork: Option<String>,
    pub(super) fingerprint: String,
    pub(super) branch: String,
    pub(super) branch_exists: bool,
    pub(super) default_branch: String,
    pub(super) open_pr: Option<github::Pr>,
    pub(super) diff: Vec<DiffLine>,
    pub(super) message: String,
    pub(super) merged: Vec<Merged>,
    pub(super) skipped: Vec<Skipped>,
    pub(super) unvoted: Vec<Link>,
}

impl Preview {
    /// Lines with this sign in the diff, for the collapsed heading.
    fn lines(&self, sign: char) -> usize {
        self.diff.iter().filter(|l| l.sign == sign).count()
    }
}

#[derive(Template)]
#[template(path = "section_pr.html")]
pub(super) struct PreviewPage {
    pub(super) me: db::User,
    pub(super) number: Option<i32>,
    pub(super) recorded: Option<store::SectionPr>,
    pub(super) blocked: Option<String>,
    pub(super) preview: Option<Preview>,
}

/// What the last saved look at the editor's fork found missing, before anything is fetched.
pub(super) fn stored_fork_missing(
    stored: Option<github::app::ForkCheck>,
    fork: &str,
) -> Vec<String> {
    match stored {
        Some(f) if f.fork.eq_ignore_ascii_case(fork) => f.missing,
        _ => vec!["not checked yet".into()],
    }
}

pub async fn preview(
    State(state): State<AppState>,
    CanEdit(me): CanEdit,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let mut p = PreviewPage {
        me,
        number: None,
        recorded: None,
        blocked: None,
        preview: None,
    };
    let app = github::app::load(&mut conn).await?;
    let target = Target::pick(app.as_ref(), &p.me.github_login);
    let snap = match load(&state, &mut conn, p.me.id, target).await? {
        Ok(s) => s,
        Err(why) => {
            p.blocked = Some(why);
            return Ok(page(p));
        }
    };
    p.number = Some(snap.number);
    p.recorded = store::section_pr(&mut conn, snap.issue_id).await?;
    if let Target::Fork(fork) = &snap.target {
        let stored = github::app::load_fork(&mut conn, &p.me.github_login).await?;
        let missing = stored_fork_missing(stored, fork);
        if !missing.is_empty() {
            let r = Refused::NoFork {
                fork: fork.clone(),
                missing,
            };
            p.blocked = Some(r.reason(snap.number));
            return Ok(page(p));
        }
    }
    drop(conn);

    // Read-only, so the server token will do; the editor's token comes after confirming.
    let prepared = match github::repo_info(&state.http, github::API, Auth::Public).await {
        Ok(info) => {
            prepare(
                &state.http,
                github::API,
                Auth::Public,
                &snap,
                &info.default_branch,
            )
            .await
        }
        Err(e) => Err(Refused::Lookup(e)),
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(r) => {
            p.blocked = Some(r.reason(snap.number));
            return Ok(page(p));
        }
    };
    p.preview = Some(Preview {
        fork: match &snap.target {
            Target::Fork(f) => Some(f.clone()),
            Target::Upstream => None,
        },
        fingerprint: format!("{:016x}", prepared.fingerprint(&snap)),
        branch: snap.branch(),
        branch_exists: prepared.branch_exists,
        default_branch: prepared.default_branch.clone(),
        diff: around_changes(diff(
            &section_lines(&prepared.base),
            &section_lines(&prepared.final_content),
        )),
        message: prepared.message(&snap),
        merged: prepared.merged.clone(),
        skipped: prepared.skipped.clone(),
        unvoted: snap.unapproved().cloned().collect(),
        open_pr: prepared.open_pr,
    });
    Ok(page(p))
}

/// What the editor confirmed, carried through the GitHub sign-in in the encrypted purpose
/// cookie: "section-pr:{issue id}:{fingerprint}".
#[derive(Debug, PartialEq)]
pub struct Pending {
    pub issue_id: i32,
    pub fingerprint: u64,
}

impl Pending {
    pub fn purpose(&self) -> String {
        format!(
            "{}{}:{:016x}",
            auth::PURPOSE_SECTION_PR,
            self.issue_id,
            self.fingerprint
        )
    }

    pub fn parse(purpose: &str) -> Option<Self> {
        let (issue, fp) = purpose
            .strip_prefix(auth::PURPOSE_SECTION_PR)?
            .split_once(':')?;
        Some(Self {
            issue_id: issue.parse().ok().filter(|n| *n > 0)?,
            fingerprint: parse_fingerprint(fp)?,
        })
    }
}

fn parse_fingerprint(s: &str) -> Option<u64> {
    (s.len() == 16)
        .then(|| u64::from_str_radix(s, 16).ok())
        .flatten()
}

#[derive(Deserialize)]
pub struct StartForm {
    fingerprint: String,
}

/// `link` is a URL and its label.
fn done(
    me: &db::User,
    tone: &'static str,
    message: String,
    link: Option<(String, &str)>,
) -> Response {
    page(Done {
        me: me.clone(),
        heading: "Section PR".into(),
        tone,
        message,
        links: link
            .map(|(url, label)| (url, label.to_string()))
            .into_iter()
            .collect(),
        back: "/community",
    })
}

/// Sends the editor through a fresh GitHub sign-in; `finish` runs when they come back.
pub async fn start(
    State(state): State<AppState>,
    CanEdit(me): CanEdit,
    jar: PrivateCookieJar,
    Form(form): Form<StartForm>,
) -> Result<Response, AppError> {
    if state.config.dev_login.is_some() {
        let msg = format!(
            "Dev login has no GitHub token, so the section PR can't be opened from here. {NOTHING}"
        );
        return Ok((StatusCode::BAD_REQUEST, done(&me, "warn", msg, None)).into_response());
    }
    let Some(fingerprint) = parse_fingerprint(&form.fingerprint) else {
        return Ok((StatusCode::BAD_REQUEST, "Reload the page and try again.").into_response());
    };
    let mut conn = state.pool.get().await?;
    let Some(draft) = store::current_draft(&mut conn).await? else {
        let msg = format!("There's no draft issue anymore. {NOTHING}");
        return Ok((StatusCode::CONFLICT, done(&me, "warn", msg, None)).into_response());
    };
    let pending = Pending {
        issue_id: draft.id,
        fingerprint,
    };
    tracing::info!(by = %me.github_login, issue = ?draft.number, "section PR requested");
    auth::authorize(&state, jar, Some(&pending.purpose()))
}

/// Runs from the sign-in callback with the editor's fresh token.
pub async fn finish(
    state: &AppState,
    editor: &db::User,
    token: &str,
    pending: Pending,
) -> Result<Response, AppError> {
    if !editor.can_edit() {
        return Ok((StatusCode::FORBIDDEN, "Readers can't change anything.").into_response());
    }
    let Some(claim) = Claim::take("section-pr".into()) else {
        let msg = "A section PR is already being written. Nothing more was written.";
        return Ok(done(editor, "warn", msg.into(), None));
    };
    let mut conn = state.pool.get().await?;
    let app = github::app::load(&mut conn).await?;
    let target = Target::pick(app.as_ref(), &editor.github_login);
    let snap = match load(state, &mut conn, editor.id, target).await? {
        Ok(s) if s.issue_id == pending.issue_id => s,
        Ok(_) => {
            let msg = format!("The draft issue changed since your preview. {NOTHING}");
            return Ok(done(editor, "warn", msg, None));
        }
        Err(why) => {
            return Ok(done(editor, "warn", format!("{why} {NOTHING}"), None));
        }
    };
    drop(conn);

    let http = write::client()?;
    // Detached, so a client disconnect can't drop it between writing and recording.
    let task = tokio::spawn({
        let (state, token, snap) = (state.clone(), token.to_string(), snap.clone());
        let (login, editor_id) = (editor.github_login.clone(), editor.id);
        async move {
            let _claim = claim;
            let result = open(
                &http,
                github::API,
                &token,
                app.as_ref(),
                &snap,
                pending.fingerprint,
            )
            .await;
            let recorded = record(&state, &snap, editor_id, &login, &result).await;
            (result, recorded)
        }
    });
    let (result, recorded) = task.await?;
    let (tone, message, link) = match result {
        Ok(o) => {
            let (tone, message) = opened_message(&o, &snap.target, recorded);
            let label = if o.number.is_some() {
                "The PR on GitHub"
            } else {
                "Open the PR on GitHub"
            };
            (tone, message, Some((o.url, label)))
        }
        Err(r) => ("error", r.outcome(snap.number), None),
    };
    Ok(done(editor, tone, message, link))
}

/// Saves the pushed head, then records the PR. False if recording failed.
async fn record(
    state: &AppState,
    snap: &Snapshot,
    editor_id: i32,
    login: &str,
    result: &Result<Opened, Refused>,
) -> bool {
    // Before anything else can fail, so a retry may force-update the branch again.
    let pushed = match result {
        Ok(o) => Some(o.head_sha.as_str()),
        Err(Refused::PrFailed { head, .. }) => Some(head.as_str()),
        Err(_) => None,
    };
    if let Some(head) = pushed {
        let (repo, branch) = (snap.target.repo(), snap.branch());
        let saved = async {
            let mut conn = state.pool.get().await?;
            store::app_state_set(&mut conn, &head_key(repo, &branch), head).await
        }
        .await;
        if let Err(e) = saved {
            tracing::error!(error = ?e, %head, "section branch head not saved");
        }
        // A fork PR is only recorded once the sync finds it; it still needs this run's cutoff.
        if matches!(snap.target, Target::Fork(_)) {
            let saved = async {
                let mut conn = state.pool.get().await?;
                let value = taken_value(head, snap.taken_at);
                store::app_state_set(&mut conn, &taken_key(repo, &branch), &value).await
            }
            .await;
            if let Err(e) = saved {
                tracing::warn!(error = ?e, %head, "section branch read time not saved");
            }
        }
    }
    // Keep the home page and the preview in step with what this run found about the fork.
    if let Target::Fork(fork) = &snap.target {
        let missing = match result {
            Ok(_) => Some(Vec::new()),
            Err(Refused::NoFork { missing, .. }) => Some(missing.clone()),
            Err(_) => None,
        };
        if let Some(missing) = missing {
            let saved = async {
                let mut conn = state.pool.get().await?;
                github::app::save_fork(&mut conn, login, fork, missing).await
            }
            .await;
            if let Err(e) = saved {
                tracing::warn!(error = ?e, %fork, "fork check not saved");
            }
        }
    }
    let o = match result {
        Ok(o) => o,
        Err(r) => {
            tracing::warn!(by = %login, refused = ?r, "section PR not written");
            return false;
        }
    };
    tracing::info!(by = %login, pr = ?o.number, repo = snap.target.repo(), merged = o.merged, "section PR written");
    // No PR yet: the open-PR sync records it once the editor opened it on GitHub.
    let Some(pr_number) = o.number else {
        return true;
    };
    let recorded = async {
        let mut conn = state.pool.get().await?;
        let new = store::NewSectionPr {
            issue_id: snap.issue_id,
            pr_number,
            branch: &snap.branch(),
            editor_id,
            head_sha: &o.head_sha,
            taken_at: snap.taken_at,
        };
        store::record_section_pr(&mut conn, &new).await
    }
    .await;
    if let Err(e) = &recorded {
        tracing::error!(error = ?e, pr = pr_number, "section PR written but not recorded");
    }
    recorded.is_ok()
}

/// Tone and message after GitHub accepted the PR; `recorded` is what `record` returned.
pub(super) fn opened_message(
    o: &Opened,
    target: &Target,
    recorded: bool,
) -> (&'static str, String) {
    let n = o.merged;
    let merging = match n {
        0 => String::new(),
        _ => format!(
            ", merging {n} contributor PR{}",
            if n == 1 { "" } else { "s" }
        ),
    };
    let what = match o.number {
        Some(pr) if o.new_pr => format!("Opened PR #{pr}{merging}."),
        Some(pr) => format!("Updated PR #{pr}{merging}."),
        None => format!(
            "Pushed the section commit to {}{merging}. Open the PR on GitHub now to finish: the link below has it \
             filled in. Votes made before you open it won't be in it; preview again for those.",
            target.repo()
        ),
    };
    if recorded {
        ("ok", what)
    } else {
        (
            "warn",
            format!(
                "{what} Recording it here failed, so the draft page doesn't show it yet and \
                 voting stays open. Open the preview again to retry."
            ),
        )
    }
}
