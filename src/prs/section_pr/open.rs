//! The GitHub side: `prepare` reads what `open` would write, and `open` writes it.

use base64::Engine as _;
use serde::Deserialize;
use serde_json::Value;

use super::{
    plan::{Merged, Skipped, mentions_twix, only_adds_links, plan},
    snapshot::{Snapshot, Target},
};
use crate::{
    github::app::{Diagnosis, OPEN_SECTION_PR},
    github::{self, Auth, write},
};

/// What `open` would write, from GitHub reads only.
#[derive(Debug)]
pub struct Prepared {
    pub default_branch: String,
    base_sha: String,
    base_tree: String,
    /// The draft file on the default branch.
    pub base: String,
    pub final_content: String,
    pub merged: Vec<Merged>,
    pub skipped: Vec<Skipped>,
    pub branch_exists: bool,
    pub open_pr: Option<github::Pr>,
}

impl Prepared {
    /// Changes whenever what would be written does, so a run can refuse to write anything
    /// other than what the editor previewed.
    pub fn fingerprint(&self, snap: &Snapshot) -> u64 {
        let mut text = format!(
            "{}\0{}\0{}\0{}",
            snap.issue_id,
            snap.target.repo(),
            self.base,
            self.final_content
        );
        for m in &self.merged {
            text.push_str(&format!("\0{}\0{}", m.number, m.head));
        }
        crate::pages::assets::fnv1a(text.as_bytes())
    }

    /// The section commit's message: the PR title, then the contributor PRs it merges.
    pub fn message(&self, snap: &Snapshot) -> String {
        let mut message = snap.title();
        if !self.merged.is_empty() {
            message.push_str("\n\nMerges contributor PRs:");
            for m in &self.merged {
                message.push_str(&format!("\n- #{} ({})", m.number, m.login));
            }
        }
        message
    }
}

/// Reads the default branch's draft file and the contributor PRs to merge in.
pub async fn prepare(
    http: &reqwest::Client,
    api: &str,
    auth: Auth<'_>,
    snap: &Snapshot,
    default_branch: &str,
) -> Result<Prepared, Refused> {
    #[derive(Deserialize)]
    struct Branch {
        commit: BranchCommit,
    }
    #[derive(Deserialize)]
    struct BranchCommit {
        sha: String,
        commit: Inner,
    }
    #[derive(Deserialize)]
    struct Inner {
        tree: Sha,
    }
    #[derive(Deserialize)]
    struct Sha {
        sha: String,
    }
    #[derive(Deserialize)]
    struct Contents {
        content: String,
    }
    #[derive(Deserialize)]
    struct Pull {
        state: String,
        head: Sha,
        base: BaseRef,
    }
    #[derive(Deserialize)]
    struct BaseRef {
        #[serde(rename = "ref")]
        branch: String,
    }
    #[derive(Deserialize)]
    struct File {
        filename: String,
        /// Missing for binary or huge diffs.
        patch: Option<String>,
    }

    let repo = format!("{api}/repos/{}", github::repo());
    let lookup = Refused::Lookup;
    let branch: Branch =
        github::get_optional(http, &format!("{repo}/branches/{default_branch}"), auth)
            .await
            .and_then(github::found)
            .map_err(lookup)?;
    let head = branch.commit.sha;
    let contents: Contents = github::get_optional(
        http,
        &format!("{repo}/contents/{}?ref={head}", snap.path()),
        auth,
    )
    .await
    .map_err(lookup)?
    .ok_or_else(|| Refused::Lookup(format!("{} isn't on {default_branch}", snap.path())))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(contents.content.replace(['\n', '\r'], ""))
        .map_err(|e| Refused::Lookup(format!("{}: {e}", snap.path())))?;
    let base = String::from_utf8(bytes)
        .map_err(|_| Refused::Lookup(format!("{} isn't UTF-8", snap.path())))?;

    let final_content = plan(&base, snap)?;
    // As submerge: only PRs that just add their links to this draft, since merging them in keeps
    // nothing else they changed.
    let (mut merged, mut skipped) = (Vec::new(), Vec::new());
    let exported = snap.exported_keys();
    for c in &snap.prs {
        let skip = |why: &str| Skipped {
            number: c.number,
            why: why.into(),
        };
        if !c.keys.iter().all(|k| exported.contains(k.as_str())) {
            skipped.push(skip("not all its links are in the section"));
            continue;
        }
        // Its login goes into the commit message, which must never mention twix.
        if mentions_twix(&c.login) {
            skipped.push(skip("its author's login can't go in the commit message"));
            continue;
        }
        // Gone (deleted fork, removed by GitHub): skip it rather than fail the whole section.
        let Some(pull) =
            github::get_optional::<Pull>(http, &format!("{repo}/pulls/{}", c.number), auth)
                .await
                .map_err(lookup)?
        else {
            skipped.push(skip("GitHub can't find it"));
            continue;
        };
        let Some(files) = github::get_optional::<Vec<File>>(
            http,
            &format!("{repo}/pulls/{}/files?per_page=100", c.number),
            auth,
        )
        .await
        .map_err(lookup)?
        else {
            skipped.push(skip("GitHub can't find it"));
            continue;
        };
        let why = if pull.state != "open" {
            Some("it's no longer open".to_string())
        } else if pull.base.branch != default_branch {
            Some(format!("it doesn't target {default_branch}"))
        } else if files.len() != 1 || files[0].filename != snap.path() {
            Some(format!("it changes files other than {}", snap.path()))
        } else if !files[0]
            .patch
            .as_deref()
            .is_some_and(|p| only_adds_links(p, &c.keys))
        {
            Some("it changes more than its own links".to_string())
        } else {
            None
        };
        match why {
            None => merged.push(Merged {
                number: c.number,
                login: c.login.clone(),
                head: pull.head.sha,
            }),
            Some(why) => skipped.push(skip(&why)),
        }
    }
    if final_content == base && merged.is_empty() {
        return Err(Refused::NothingToDo);
    }

    let branch_name = snap.branch();
    let target = format!("{api}/repos/{}", snap.target.repo());
    let existing =
        github::get_optional::<Value>(http, &format!("{target}/git/ref/heads/{branch_name}"), auth)
            .await
            .map_err(lookup)?;
    let branch_exists = existing.is_some();
    // Never force over commits someone else pushed to the branch (or a same-named branch).
    if let Some(r) = existing {
        let head = r["object"]["sha"].as_str();
        if head.is_none() || head != snap.pushed_head.as_deref() {
            return Err(Refused::BranchTaken(branch_name));
        }
    }
    let open: Vec<github::Pr> = github::get_optional(
        http,
        &format!(
            "{repo}/pulls?head={}:{branch_name}&state=open",
            snap.target.owner()
        ),
        auth,
    )
    .await
    .and_then(github::found)
    .map_err(lookup)?;
    // Anyone can open a PR from a fork's branch; only the fork owner's counts. A branch in the
    // TWIR repo needs push access to create, so any PR from it is ours.
    let (mine, others): (Vec<_>, Vec<_>) = open.into_iter().partition(|p| match &snap.target {
        Target::Upstream => true,
        Target::Fork(_) => p
            .user
            .as_ref()
            .is_some_and(|u| u.login.eq_ignore_ascii_case(snap.target.owner())),
    });
    let open_pr = mine.into_iter().next();
    if open_pr.is_none()
        && let Some(p) = others.first()
    {
        return Err(Refused::ForeignPr(p.number));
    }
    // One section PR at a time, e.g. not a new one upstream while a fork's is still open.
    if let Some(n) = snap.open_section_pr
        && open_pr.as_ref().map(|p| p.number) != Some(n)
    {
        return Err(Refused::OtherPrOpen(n));
    }
    Ok(Prepared {
        default_branch: default_branch.to_string(),
        base_sha: head,
        base_tree: branch.commit.commit.tree.sha,
        base,
        final_content,
        merged,
        skipped,
        branch_exists,
        open_pr,
    })
}

#[derive(Debug, PartialEq)]
pub struct Opened {
    /// None when the branch went to a fork with no PR yet: `url` is then GitHub's page for
    /// opening it.
    pub number: Option<i32>,
    pub url: String,
    pub head_sha: String,
    pub new_pr: bool,
    pub new_branch: bool,
    /// Contributor PRs merged in.
    pub merged: usize,
}

/// Why nothing (or, for `PrFailed`, only the branch) was written.
#[derive(Debug, PartialEq)]
pub enum Refused {
    /// The GitHub App lacks contents or pull request write access.
    NoApp,
    /// The editor's own GitHub account can't push to the repo.
    NoAccess,
    /// The editor's fork can't take the branch, and why.
    NoFork {
        fork: String,
        missing: Vec<String>,
    },
    /// Someone other than the fork's owner opened a PR from its branch.
    ForeignPr(i32),
    /// Another section PR for this issue is still open.
    OtherPrOpen(i32),
    Lookup(String),
    NoSection,
    /// Links in the file's section that twix has no item for.
    UnknownLinks(Vec<String>),
    NothingToDo,
    /// The branch exists with commits not pushed from here.
    BranchTaken(String),
    /// What would be written differs from the preview.
    Changed,
    /// It would touch the default branch or mention twix.
    Unsafe(&'static str),
    /// A write failed before the branch moved: GitHub shows no change.
    Failed(String),
    /// The branch moved to `head`, but the PR couldn't be opened.
    PrFailed {
        error: String,
        head: String,
    },
}

/// Checks the app, the editor's push access and that nothing changed since the preview
/// (`expected`). Then writes the section commit, moves the section branch to it and opens the PR if
/// none is open (in the TWIR repo only). The section branch is the only ref it ever writes.
pub async fn open(
    http: &reqwest::Client,
    api: &str,
    token: &str,
    app: Option<&Diagnosis>,
    snap: &Snapshot,
    expected: u64,
) -> Result<Opened, Refused> {
    let (info, reads) = match &snap.target {
        Target::Upstream => {
            if !app.is_some_and(|d| d.allows(&OPEN_SECTION_PR)) {
                return Err(Refused::NoApp);
            }
            let auth = Auth::User(token);
            let info = github::repo_info(http, api, auth)
                .await
                .map_err(Refused::Lookup)?;
            if !info.push {
                return Err(Refused::NoAccess);
            }
            (info, auth)
        }
        Target::Fork(fork) => {
            let (mine, missing) = github::app::fork_missing(http, api, token, fork)
                .await
                .map_err(|e| Refused::Lookup(e.to_string()))?;
            let Some(mine) = mine.filter(|_| missing.is_empty()) else {
                return Err(Refused::NoFork {
                    fork: fork.clone(),
                    missing,
                });
            };
            if snap.branch() == mine.default_branch {
                return Err(Refused::Unsafe(
                    "the section branch is the fork's default branch",
                ));
            }
            // The editor's token reaches only the fork; the TWIR repo is public.
            let info = github::repo_info(http, api, Auth::Public)
                .await
                .map_err(Refused::Lookup)?;
            (info, Auth::Public)
        }
    };
    let branch = snap.branch();
    if branch == info.default_branch {
        return Err(Refused::Unsafe("the section branch is the default branch"));
    }
    let p = prepare(http, api, reads, snap, &info.default_branch).await?;
    if p.fingerprint(snap) != expected {
        return Err(Refused::Changed);
    }
    let message = p.message(snap);
    if [branch.as_str(), &snap.title(), &snap.body(), &message]
        .into_iter()
        .any(mentions_twix)
    {
        return Err(Refused::Unsafe(
            "a commit message or the PR would mention twix",
        ));
    }

    let gh = write::Writer {
        http,
        api,
        repo: snap.target.repo(),
        token,
    };
    let failed = Refused::Failed;
    let tree = gh
        .create_tree(&p.base_tree, &snap.path(), &p.final_content)
        .await
        .map_err(failed)?;
    let parents: Vec<&str> = std::iter::once(p.base_sha.as_str())
        .chain(p.merged.iter().map(|m| m.head.as_str()))
        .collect();
    let parent = gh
        .create_commit(&message, &tree, &parents)
        .await
        .map_err(failed)?;
    if p.branch_exists {
        gh.force_branch(&branch, &parent).await
    } else {
        gh.create_branch(&branch, &parent).await
    }
    .map_err(failed)?;

    let (pr, new_pr) = match (p.open_pr, &snap.target) {
        (Some(pr), _) => (pr, false),
        // Opening it needs the app on the TWIR repo: the editor does it on GitHub.
        (None, Target::Fork(_)) => {
            return Ok(Opened {
                number: None,
                url: snap.compare_url(&p.default_branch),
                head_sha: parent,
                new_pr: false,
                new_branch: !p.branch_exists,
                merged: p.merged.len(),
            });
        }
        (None, Target::Upstream) => {
            let pr = gh
                .open_pr(&snap.title(), &branch, &p.default_branch, &snap.body())
                .await
                .map_err(|error| Refused::PrFailed {
                    error,
                    head: parent.clone(),
                })?;
            (pr, true)
        }
    };
    Ok(Opened {
        number: Some(pr.number),
        url: pr.html_url,
        head_sha: parent,
        new_pr,
        new_branch: !p.branch_exists,
        merged: p.merged.len(),
    })
}
