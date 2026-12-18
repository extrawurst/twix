use axum::{
    Json,
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use std::collections::HashSet;

use askama::Template;
use base64::Engine as _;

use super::{
    open::{Opened, Refused, open, prepare},
    plan::{Merged, Skipped, only_adds_links, plan},
    *,
};
use crate::{
    db,
    github::mock::{Log, Request, not_found, writes},
    github::{self, Auth, app::Diagnosis},
};

const TOKEN: &str = "user-token";
const REPO: &str = "/repos/rust-lang/this-week-in-rust";
const FILE: &str = "2026-12-16-this-week-in-rust.md";
const HEAD: &str = "1111111111111111111111111111111111111111";
const OID_ALICE: &str = "a11ce00000000000000000000000000000000000";
const BRANCH: &str = "community-updates-682";
const FORK: &str = "/repos/ed/this-week-in-rust";

const BASE: &str = "\
Title: This Week in Rust 682
Number: 682

## Updates from Rust Community

<!--
Each submitted link should be of the form:

* [Title of the linked Page](https://example.com/my_article)
-->

### Official

### Foundation
* [Merged earlier](https://merged.example/a)

### Observations/Thoughts
* [Denied one](https://denied.example/x)

## Crate of the Week

* [not a community link](https://crates.io/crates/foo)
";

fn link(id: i32, key: &str, cat: &str, title: &str, approved: bool) -> Link {
    Link {
        source: Source::Item(id),
        keys: vec![key.into()],
        category: cat.into(),
        tags: String::new(),
        title: title.into(),
        url: format!("https://{key}"),
        approved,
    }
}

fn pr(number: i32, login: &str, keys: &[&str]) -> ContributorPr {
    ContributorPr {
        number,
        login: login.into(),
        keys: keys.iter().map(ToString::to_string).collect(),
    }
}

/// Contributor PRs: Alice's can be merged in; Bob's touches a file outside draft/; Carol's
/// has a second, denied link; Dave's was closed meanwhile; Erin's targets another branch;
/// Fay's adds an event line too; twixfan's login can't go in a commit message.
/// The editor submitted one link directly.
fn snapshot() -> Snapshot {
    let bob = link(
        2,
        "bob.example/post",
        "Observations/Thoughts",
        "Bob's post",
        true,
    );
    let alice = link(3, "alice.example/post", "Research", "Alice's post", false);
    let carol = link(4, "carol.example/post", "Official", "Carol's post", false);
    let dave = link(5, "dave.example/post", "Official", "Dave's post", true);
    let merged = link(1, "merged.example/a", "Foundation", "Merged earlier", true);
    let editor = link(
        6,
        "editor.example/new",
        "Foundation",
        "Editor's pick",
        false,
    );
    let links = vec![merged, bob, alice, carol, dave, editor];
    let mut known: HashSet<String> = links.iter().map(|l| l.keys[0].clone()).collect();
    known.insert("denied.example/x".into());
    Snapshot {
        issue_id: 7,
        number: 682,
        file: FILE.into(),
        links,
        known,
        target: Target::Upstream,
        pushed_head: Some("old".into()),
        open_section_pr: None,
        taken_at: chrono::Utc::now(),
        prs: vec![
            pr(101, "alice", &["alice.example/post"]),
            pr(102, "bob", &["bob.example/post"]),
            pr(103, "carol", &["carol.example/post", "denied.example/x"]),
            pr(104, "dave", &["dave.example/post"]),
            pr(105, "erin", &["merged.example/a"]),
            pr(106, "fay", &["editor.example/new"]),
            pr(107, "twixfan", &["dave.example/post"]),
            pr(108, "gina", &["dave.example/post"]),
            pr(109, "hal", &["dave.example/post"]),
        ],
    }
}

struct Mock {
    base: String,
    push: bool,
    default_branch: &'static str,
    branch_exists: bool,
    open_pr: Option<i32>,
    /// Answer POST /git/commits with a 500 from this call on (1-based).
    fail_commit: Option<usize>,
    pr_status: StatusCode,
    /// How ready the editor's fork is.
    fork: Fork,
    /// The fork's default branch.
    fork_default: &'static str,
    /// Who opened `open_pr`.
    pr_author: &'static str,
    /// Branch writes succeed, but GitHub's answer isn't the expected JSON.
    garbled_ref: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Fork {
    Ready,
    Missing,
    NoPush,
    NoApp,
    NotListed,
    ReadOnly,
}

impl Default for Mock {
    fn default() -> Self {
        Self {
            base: BASE.into(),
            push: true,
            default_branch: "main",
            branch_exists: false,
            open_pr: None,
            fail_commit: None,
            pr_status: StatusCode::CREATED,
            fork: Fork::Ready,
            fork_default: "main",
            pr_author: "ed",
            garbled_ref: false,
        }
    }
}

async fn serve(mock: Mock) -> (String, Log) {
    github::mock::serve(move |r, n| respond(&mock, r, n)).await
}

/// The PR at the URL the tests expect.
fn pr_json(number: i32) -> Value {
    let mut pr = github::mock::pr(number);
    pr["html_url"] = json!(format!("https://github.com/pr/{number}"));
    pr
}

/// GitHub as far as the section PR goes; `n` counts calls to the same method and path.
fn respond(mock: &Mock, r: &Request, n: usize) -> Response {
    match (&r.method, r.path.as_str()) {
        (&Method::GET, FORK) if mock.fork != Fork::Missing => {
            return Json(json!({
                "default_branch": mock.fork_default,
                "permissions": { "push": mock.fork != Fork::NoPush },
                "parent": { "full_name": "rust-lang/this-week-in-rust" },
            }))
            .into_response();
        }
        (&Method::GET, "/user/installations") if mock.fork == Fork::NoApp => {
            return Json(json!({ "installations": [] })).into_response();
        }
        (&Method::GET, "/user/installations") => {
            let contents = if mock.fork == Fork::ReadOnly {
                "read"
            } else {
                "write"
            };
            return Json(json!({ "installations": [{
                "id": 7, "account": { "login": "ed" }, "repository_selection": "selected",
                "permissions": { "contents": contents, "metadata": "read" },
            }]}))
            .into_response();
        }
        (&Method::GET, "/user/installations/7/repositories") => {
            let repos = if mock.fork == Fork::NotListed {
                json!([])
            } else {
                json!([{ "full_name": "ed/this-week-in-rust" }])
            };
            return Json(json!({ "repositories": repos })).into_response();
        }
        _ => {}
    }
    let path = r
        .path
        .strip_prefix(REPO)
        .or_else(|| r.path.strip_prefix(FORK))
        .unwrap_or(&r.path);
    match (&r.method, path) {
        (&Method::GET, "") => Json(json!({
            "default_branch": mock.default_branch,
            "permissions": { "admin": false, "push": mock.push, "pull": true },
        }))
        .into_response(),
        (&Method::GET, p) if p == format!("/branches/{}", mock.default_branch) => Json(json!({
            "commit": { "sha": HEAD, "commit": { "tree": { "sha": "tree-0" } } },
        }))
        .into_response(),
        (&Method::GET, p) if p == format!("/contents/draft/{FILE}") => {
            let content = base64::engine::general_purpose::STANDARD.encode(&mock.base);
            // GitHub wraps the base64 at 60 columns.
            let wrapped: Vec<String> = content
                .as_bytes()
                .chunks(60)
                .map(|c| String::from_utf8(c.to_vec()).unwrap())
                .collect();
            Json(json!({ "content": wrapped.join("\n"), "encoding": "base64" })).into_response()
        }
        (&Method::GET, "/pulls/108" | "/pulls/109/files") => not_found(),
        (&Method::GET, p) if p.starts_with("/pulls/") && !p.ends_with("/files") => {
            let n = &p["/pulls/".len()..];
            Json(json!({
                "state": if n == "104" { "closed" } else { "open" },
                "head": { "sha": if n == "101" { OID_ALICE.to_string() } else { format!("head-{n}") } },
                "base": { "ref": if n == "105" { "old" } else { "main" } },
            }))
            .into_response()
        }
        (&Method::GET, p) if p.starts_with("/pulls/") => {
            let n = p.trim_start_matches("/pulls/").trim_end_matches("/files");
            let added = match n {
                "101" => "* [Alice's post](https://alice.example/post?utm_source=x)",
                "106" => "* [Fay's post](https://fay.example/post)\n+* Rust meetup, Berlin",
                _ => "* [Some post](https://example.com/)",
            };
            let mut files = vec![json!({
                "filename": format!("draft/{FILE}"),
                "patch": format!("@@ -12,0 +13,2 @@ ### Research\n+{added}\n+"),
            })];
            if n == "102" {
                files.push(json!({ "filename": "README.md", "patch": "@@ -1 +1 @@\n-a\n+b" }));
            }
            Json(files).into_response()
        }
        (&Method::GET, p) if p == format!("/git/ref/heads/{BRANCH}") => {
            if mock.branch_exists {
                Json(json!({ "ref": format!("refs/heads/{BRANCH}"), "object": { "sha": "old" } }))
                    .into_response()
            } else {
                not_found()
            }
        }
        (&Method::GET, "/pulls") => Json(mock.open_pr.map_or_default(|n| {
            let mut pr = pr_json(n);
            pr["user"]["login"] = json!(mock.pr_author);
            vec![pr]
        }))
        .into_response(),
        (&Method::POST, "/git/trees") => (
            StatusCode::CREATED,
            Json(json!({ "sha": format!("tree-{n}") })),
        )
            .into_response(),
        (&Method::POST, "/git/commits") if mock.fail_commit.is_some_and(|f| n >= f) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "message": "boom" })),
        )
            .into_response(),
        (&Method::POST, "/git/commits") => (
            StatusCode::CREATED,
            Json(json!({ "sha": format!("commit-{n}") })),
        )
            .into_response(),
        (&Method::POST, "/git/refs") | (&Method::PATCH, _) if mock.garbled_ref => {
            (StatusCode::CREATED, "not json").into_response()
        }
        (&Method::POST, "/git/refs") => (
            StatusCode::CREATED,
            Json(json!({ "ref": "x", "object": {} })),
        )
            .into_response(),
        (&Method::PATCH, p) if p == format!("/git/refs/heads/{BRANCH}") => {
            Json(json!({ "ref": "x", "object": {} })).into_response()
        }
        (&Method::POST, "/pulls") => (
            mock.pr_status,
            Json({
                let mut pr = pr_json(9160);
                pr["message"] = json!("nope");
                pr
            }),
        )
            .into_response(),
        _ => not_found(),
    }
}

/// The fingerprint a preview of the same state would have shown.
async fn previewed(api: &str, snap: &Snapshot) -> u64 {
    let http = reqwest::Client::new();
    prepare(&http, api, Auth::Public, snap, "main")
        .await
        .map_or_default(|p| p.fingerprint(snap))
}

fn app(contents: &str) -> Diagnosis {
    Diagnosis {
        checked_at: chrono::Utc::now(),
        checked_by: "ed".into(),
        seen_on: vec![],
        install: Some(github::app::Install {
            selection: "all".into(),
            repo_included: true,
            permissions: [
                ("contents".into(), contents.into()),
                ("pull_requests".into(), "write".into()),
            ]
            .into(),
        }),
    }
}

async fn run_with(
    mock: Mock,
    snap: &Snapshot,
    app: Diagnosis,
) -> (Result<Opened, Refused>, Vec<Request>) {
    let (api, log) = serve(mock).await;
    let expected = previewed(&api, snap).await;
    log.lock().unwrap().clear();
    let http = reqwest::Client::new();
    let result = open(&http, &api, TOKEN, Some(&app), snap, expected).await;
    let log = log.lock().unwrap().clone();
    for r in &log {
        assert_eq!(r.auth.as_deref(), Some("Bearer user-token"), "{r:?}");
        assert!(r.path.starts_with(REPO), "unexpected request {r:?}");
    }
    (result, log)
}

async fn run(mock: Mock) -> (Result<Opened, Refused>, Vec<Request>) {
    run_with(mock, &snapshot(), app("write")).await
}

fn sig(r: &Request) -> String {
    let path = r.path.strip_prefix(REPO).unwrap_or(&r.path);
    format!("{} {path}", r.method)
}

fn commit_bodies(log: &[Request]) -> Vec<&Value> {
    log.iter()
        .filter(|r| r.method == Method::POST && r.path.ends_with("/git/commits"))
        .filter_map(|r| r.body.as_ref())
        .collect()
}

#[tokio::test]
async fn one_commit_merges_in_the_contributor_prs_it_can_and_opens_the_pr() {
    let (result, log) = run(Mock::default()).await;
    assert_eq!(
        result,
        Ok(Opened {
            number: Some(9160),
            url: "https://github.com/pr/9160".into(),
            head_sha: "commit-1".into(),
            new_pr: true,
            new_branch: true,
            merged: 1,
        })
    );
    let sigs: Vec<String> = log.iter().map(sig).collect();
    assert_eq!(
        sigs,
        [
            "GET ".to_string(),
            "GET /branches/main".into(),
            format!("GET /contents/draft/{FILE}"),
            // Carol's PR has a denied link and twixfan's login is refused: not looked up.
            "GET /pulls/101".into(),
            "GET /pulls/101/files".into(),
            "GET /pulls/102".into(),
            "GET /pulls/102/files".into(),
            "GET /pulls/104".into(),
            "GET /pulls/104/files".into(),
            "GET /pulls/105".into(),
            "GET /pulls/105/files".into(),
            "GET /pulls/106".into(),
            "GET /pulls/106/files".into(),
            "GET /pulls/108".into(),
            "GET /pulls/109".into(),
            "GET /pulls/109/files".into(),
            format!("GET /git/ref/heads/{BRANCH}"),
            "GET /pulls".into(),
            "POST /git/trees".into(),
            "POST /git/commits".into(),
            "POST /git/refs".into(),
            "POST /pulls".into(),
        ]
    );
    assert_eq!(
        log[2].query.as_deref(),
        Some(format!("ref={HEAD}").as_str())
    );
    assert_eq!(
        log[17].query.as_deref(),
        Some(format!("head=rust-lang:{BRANCH}&state=open").as_str())
    );

    // One commit by the token's user: the default branch plus Alice's own head as parents.
    let commits = commit_bodies(&log);
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].get("author"), None);
    assert_eq!(commits[0].get("committer"), None);
    assert_eq!(commits[0]["parents"], json!([HEAD, OID_ALICE]));
    assert_eq!(
        commits[0]["message"],
        "Community updates for issue 682\n\nMerges contributor PRs:\n- #101 (alice)"
    );

    let trees: Vec<&Value> = log
        .iter()
        .filter(|r| r.path.ends_with("/git/trees"))
        .filter_map(|r| r.body.as_ref())
        .collect();
    assert_eq!(trees[0]["base_tree"], "tree-0");
    let content = trees[0]["tree"][0]["content"].as_str().unwrap();
    assert_eq!(
        trees[0]["tree"],
        json!([{ "path": format!("draft/{FILE}"), "mode": "100644", "type": "blob", "content": content }])
    );
    assert_eq!(commits[0]["tree"], "tree-1");
    assert_eq!(content, snapshot().apply(BASE).unwrap());
    assert!(!content.contains("denied.example"));
    assert!(content.contains("Each submitted link should be of the form"));

    let w = writes(&log);
    assert_eq!(
        w[2].body,
        Some(json!({ "ref": format!("refs/heads/{BRANCH}"), "sha": "commit-1" }))
    );
    assert_eq!(
        w[3].body,
        Some(json!({
            "title": "Community updates for issue 682",
            "head": BRANCH,
            "base": "main",
            "body": snapshot().body(),
        }))
    );
}

#[tokio::test]
async fn a_garbled_answer_to_a_branch_write_still_opens_the_pr() {
    for branch_exists in [false, true] {
        let mock = Mock {
            branch_exists,
            garbled_ref: true,
            ..Default::default()
        };
        let (result, _log) = run(mock).await;
        assert!(result.unwrap().new_pr, "branch_exists={branch_exists}");
    }
}

#[tokio::test]
async fn the_preview_names_prs_it_cannot_merge_in() {
    let (api, _log) = serve(Mock::default()).await;
    let http = reqwest::Client::new();
    let p = prepare(&http, &api, Auth::Public, &snapshot(), "main")
        .await
        .unwrap();
    let merged: Vec<i32> = p.merged.iter().map(|m| m.number).collect();
    assert_eq!(merged, [101]);
    let skipped: Vec<(i32, &str)> = p
        .skipped
        .iter()
        .map(|k| (k.number, k.why.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (
                102,
                "it changes files other than draft/2026-12-16-this-week-in-rust.md"
            ),
            (103, "not all its links are in the section"),
            (104, "it's no longer open"),
            (105, "it doesn't target main"),
            (106, "it changes more than its own links"),
            (107, "its author's login can't go in the commit message"),
            (108, "GitHub can't find it"),
            (109, "GitHub can't find it"),
        ]
    );
}

#[tokio::test]
async fn an_existing_branch_is_force_updated_and_an_open_pr_reused() {
    let mock = Mock {
        branch_exists: true,
        open_pr: Some(9100),
        ..Default::default()
    };
    let (result, log) = run(mock).await;
    let opened = result.unwrap();
    assert_eq!(
        (opened.number, opened.new_pr, opened.new_branch),
        (Some(9100), false, false)
    );
    let w = writes(&log);
    let last = w.last().unwrap();
    assert_eq!(sig(last), format!("PATCH /git/refs/heads/{BRANCH}"));
    assert_eq!(last.body, Some(json!({ "sha": "commit-1", "force": true })));
    assert!(!w.iter().any(|r| r.path.ends_with("/pulls")), "{w:?}");
}

#[tokio::test]
async fn an_existing_branch_without_open_pr_gets_a_new_pr() {
    let mock = Mock {
        branch_exists: true,
        ..Default::default()
    };
    let (result, log) = run(mock).await;
    assert!(result.unwrap().new_pr);
    let w = writes(&log);
    assert_eq!(
        sig(w[w.len() - 2]),
        format!("PATCH /git/refs/heads/{BRANCH}")
    );
    assert_eq!(sig(w[w.len() - 1]), "POST /pulls");
}

/// Whatever the run, the section branch is the only ref written and the PR merges into the
/// default branch.
#[tokio::test]
async fn only_the_section_branch_is_ever_written() {
    for mock in [
        Mock::default(),
        Mock {
            branch_exists: true,
            ..Default::default()
        },
    ] {
        let (_, log) = run(mock).await;
        for r in writes(&log) {
            match sig(r).as_str() {
                "POST /git/trees" | "POST /git/commits" => {}
                "POST /git/refs" => assert_eq!(
                    r.body.as_ref().unwrap()["ref"],
                    format!("refs/heads/{BRANCH}")
                ),
                "POST /pulls" => assert_eq!(r.body.as_ref().unwrap()["head"], BRANCH),
                s => assert_eq!(s, format!("PATCH /git/refs/heads/{BRANCH}")),
            }
        }
    }
    // A default branch named like the section branch is refused before anything is written.
    let mock = Mock {
        default_branch: BRANCH,
        ..Default::default()
    };
    let (api, log) = serve(mock).await;
    let http = reqwest::Client::new();
    let result = open(&http, &api, TOKEN, Some(&app("write")), &snapshot(), 0).await;
    assert!(matches!(result, Err(Refused::Unsafe(_))), "{result:?}");
    assert!(writes(&log.lock().unwrap()).is_empty());
}

#[tokio::test]
async fn nothing_it_writes_mentions_twix() {
    for mock in [
        Mock::default(),
        Mock {
            branch_exists: true,
            ..Default::default()
        },
    ] {
        let (result, log) = run(mock).await;
        assert!(result.is_ok(), "{result:?}");
        for r in writes(&log) {
            let text = format!("{} {}", r.path, r.body.as_ref().unwrap());
            assert!(!text.to_lowercase().contains("twix"), "{text}");
        }
    }
}

#[tokio::test]
async fn nothing_is_written_without_push_access_or_app_permission() {
    let mock = Mock {
        push: false,
        ..Default::default()
    };
    let (result, log) = run(mock).await;
    assert_eq!(result, Err(Refused::NoAccess));
    assert_eq!(log.len(), 1, "{log:?}");

    let (result, log) = run_with(Mock::default(), &snapshot(), app("read")).await;
    assert_eq!(result, Err(Refused::NoApp));
    assert!(log.is_empty(), "{log:?}");
}

#[tokio::test]
async fn nothing_is_written_for_unknown_links_or_a_missing_section() {
    let mut snap = snapshot();
    snap.known.remove("denied.example/x");
    let (result, log) = run_with(Mock::default(), &snap, app("write")).await;
    assert_eq!(
        result,
        Err(Refused::UnknownLinks(vec![
            "https://denied.example/x".into()
        ]))
    );
    assert!(writes(&log).is_empty(), "{log:?}");

    let mock = Mock {
        base: BASE.replace("## Updates from Rust Community", "## Something else"),
        ..Default::default()
    };
    let (result, log) = run(mock).await;
    assert_eq!(result, Err(Refused::NoSection));
    assert!(writes(&log).is_empty(), "{log:?}");
}

#[tokio::test]
async fn a_branch_with_commits_not_pushed_from_here_is_left_alone() {
    for pushed_head in [None, Some("someone-elses-fix".to_string())] {
        let mut snap = snapshot();
        snap.pushed_head = pushed_head;
        let mock = Mock {
            branch_exists: true,
            ..Default::default()
        };
        let (result, log) = run_with(mock, &snap, app("write")).await;
        assert_eq!(result, Err(Refused::BranchTaken(BRANCH.into())));
        assert!(writes(&log).is_empty(), "{log:?}");
    }
}

#[tokio::test]
async fn nothing_is_written_when_it_differs_from_the_preview() {
    let (api, log) = serve(Mock::default()).await;
    let mut snap = snapshot();
    let expected = previewed(&api, &snap).await;
    snap.links[5].title = "Renamed since".into();
    let http = reqwest::Client::new();
    let result = open(&http, &api, TOKEN, Some(&app("write")), &snap, expected).await;
    assert_eq!(result, Err(Refused::Changed));
    assert!(writes(&log.lock().unwrap()).is_empty());
}

#[tokio::test]
async fn a_failure_midway_leaves_the_ref_untouched() {
    let mock = Mock {
        fail_commit: Some(1),
        ..Default::default()
    };
    let (result, log) = run(mock).await;
    assert!(matches!(result, Err(Refused::Failed(_))), "{result:?}");
    assert!(
        !log.iter().any(|r| r.path.contains("/git/refs")
            || (r.path.ends_with("/pulls") && r.method == Method::POST)),
        "{log:?}"
    );
}

#[tokio::test]
async fn a_failed_pr_is_reported_after_the_branch_moved() {
    let mock = Mock {
        pr_status: StatusCode::UNPROCESSABLE_ENTITY,
        ..Default::default()
    };
    let (result, _) = run(mock).await;
    assert_eq!(
        result,
        Err(Refused::PrFailed {
            error: "422 Unprocessable Entity: nope".into(),
            head: "commit-1".into()
        })
    );
}

async fn run_fork(mock: Mock) -> (Result<Opened, Refused>, Vec<Request>) {
    run_fork_with(mock, snapshot()).await
}

async fn run_fork_with(mock: Mock, snap: Snapshot) -> (Result<Opened, Refused>, Vec<Request>) {
    let snap = Snapshot {
        target: Target::Fork("ed/this-week-in-rust".into()),
        ..snap
    };
    let (api, log) = serve(mock).await;
    let expected = previewed(&api, &snap).await;
    log.lock().unwrap().clear();
    let http = reqwest::Client::new();
    // No app on the TWIR repo: that's when the fork is used.
    let result = open(&http, &api, TOKEN, None, &snap, expected).await;
    let log = log.lock().unwrap().clone();
    (result, log)
}

#[tokio::test]
async fn without_the_app_the_branch_goes_to_the_fork_and_the_editor_opens_the_pr() {
    let (result, log) = run_fork(Mock::default()).await;
    let opened = result.unwrap();
    assert_eq!(opened.number, None);
    assert_eq!(opened.head_sha, "commit-1");
    assert!(
        opened.url.starts_with(&format!(
            "https://github.com/rust-lang/this-week-in-rust/compare/main...ed:{BRANCH}?expand=1&title=Community+updates+for+issue+682&body="
        )),
        "{}",
        opened.url
    );
    // Every write goes to the fork, with the editor's token; no PR is created.
    let w = writes(&log);
    assert_eq!(w.len(), 3, "{w:?}");
    for r in &w {
        assert!(r.path.starts_with(FORK), "{r:?}");
        assert_eq!(r.auth.as_deref(), Some("Bearer user-token"), "{r:?}");
    }
    assert_eq!(
        w.last().unwrap().body,
        Some(json!({ "ref": format!("refs/heads/{BRANCH}"), "sha": "commit-1" }))
    );
    // The TWIR repo is only read, never with the editor's token.
    for r in log.iter().filter(|r| r.path.starts_with(REPO)) {
        assert_eq!(r.method, Method::GET, "{r:?}");
        assert_ne!(r.auth.as_deref(), Some("Bearer user-token"), "{r:?}");
    }
    // The open-PR lookup asks for the fork's branch.
    let pulls = log
        .iter()
        .find(|r| r.path == format!("{REPO}/pulls"))
        .unwrap();
    assert_eq!(
        pulls.query.as_deref(),
        Some(format!("head=ed:{BRANCH}&state=open").as_str())
    );
    let (tone, msg) = opened_message(&opened, &Target::Fork("ed/this-week-in-rust".into()), true);
    assert_eq!(tone, "ok");
    assert!(
        msg.starts_with(
            "Pushed the section commit to ed/this-week-in-rust, merging 1 contributor PR."
        ),
        "{msg}"
    );
}

#[tokio::test]
async fn a_fork_pr_already_open_is_updated_by_the_push() {
    let mock = Mock {
        branch_exists: true,
        open_pr: Some(9200),
        ..Default::default()
    };
    let (result, log) = run_fork(mock).await;
    let opened = result.unwrap();
    assert_eq!((opened.number, opened.new_pr), (Some(9200), false));
    let w = writes(&log);
    let last = w.last().unwrap();
    assert_eq!(
        (&last.method, last.path.as_str()),
        (
            &Method::PATCH,
            format!("{FORK}/git/refs/heads/{BRANCH}").as_str()
        )
    );
    assert!(w.iter().all(|r| r.path.starts_with(FORK)), "{w:?}");
}

#[tokio::test]
async fn a_pr_someone_else_opened_from_the_fork_branch_is_refused() {
    let (result, log) = run_fork(Mock {
        open_pr: Some(9200),
        pr_author: "mallory",
        ..Default::default()
    })
    .await;
    assert_eq!(result, Err(Refused::ForeignPr(9200)));
    assert!(writes(&log).is_empty(), "{log:?}");
}

#[tokio::test]
async fn no_second_section_pr_while_one_is_open() {
    let snap = Snapshot {
        open_section_pr: Some(9100),
        ..snapshot()
    };
    let (result, log) = run_fork_with(Mock::default(), snap).await;
    assert_eq!(result, Err(Refused::OtherPrOpen(9100)));
    assert!(writes(&log).is_empty(), "{log:?}");
}

#[tokio::test]
async fn a_fork_branch_we_did_not_push_is_left_alone() {
    let snap = Snapshot {
        pushed_head: None,
        ..snapshot()
    };
    let mock = Mock {
        branch_exists: true,
        ..Default::default()
    };
    let (result, log) = run_fork_with(mock, snap).await;
    assert_eq!(result, Err(Refused::BranchTaken(BRANCH.into())));
    assert!(writes(&log).is_empty(), "{log:?}");
}

#[tokio::test]
async fn each_way_a_fork_is_not_ready_is_named_and_nothing_is_written() {
    for (fork, why) in [
        (Fork::NoPush, "no push access to ed/this-week-in-rust"),
        (Fork::NoApp, "app not installed on ed"),
        (
            Fork::NotListed,
            "ed/this-week-in-rust not among the installation's repositories",
        ),
        (Fork::ReadOnly, "contents: write"),
    ] {
        let (result, log) = run_fork(Mock {
            fork,
            ..Default::default()
        })
        .await;
        let Err(Refused::NoFork { missing, .. }) = &result else {
            panic!("{result:?}");
        };
        assert!(
            missing.iter().any(|m| m.contains(why)),
            "{missing:?} vs {why}"
        );
        assert!(writes(&log).is_empty(), "{log:?}");
    }
}

#[tokio::test]
async fn the_forks_default_branch_is_never_the_section_branch() {
    let (result, log) = run_fork(Mock {
        fork_default: BRANCH,
        ..Default::default()
    })
    .await;
    assert!(matches!(result, Err(Refused::Unsafe(_))), "{result:?}");
    assert!(writes(&log).is_empty(), "{log:?}");
}

#[test]
fn the_preview_needs_a_saved_ready_check_of_this_fork() {
    let check = |fork: &str, missing: Vec<String>| github::app::ForkCheck {
        checked_at: chrono::Utc::now(),
        fork: fork.into(),
        missing,
    };
    let fork = "ed/this-week-in-rust";
    let ready = stored_fork_missing(Some(check("Ed/This-Week-In-Rust", vec![])), fork);
    assert_eq!(ready, Vec::<String>::new());
    assert_eq!(stored_fork_missing(None, fork), ["not checked yet"]);
    assert_eq!(
        stored_fork_missing(Some(check("ed/other", vec![])), fork),
        ["not checked yet"]
    );
    assert_eq!(
        stored_fork_missing(Some(check(fork, vec!["no push access".into()])), fork),
        ["no push access"]
    );
}

#[test]
fn head_keys_ignore_case_and_keep_the_twir_repos_old_key() {
    assert_eq!(
        head_key("Ed/This-Week-In-Rust", BRANCH),
        head_key("ed/this-week-in-rust", BRANCH)
    );
    assert_ne!(
        head_key("ed/this-week-in-rust", BRANCH),
        head_key(github::repo(), BRANCH)
    );
    assert_eq!(
        head_key(&github::repo().to_uppercase(), BRANCH),
        format!("section_pr_head:{BRANCH}")
    );
}

#[test]
fn the_twir_repo_wins_once_the_app_can_open_the_pr_there() {
    assert_eq!(Target::pick(Some(&app("write")), "ed"), Target::Upstream);
    let fork = Target::Fork("ed/this-week-in-rust".into());
    assert_eq!(Target::pick(Some(&app("read")), "ed"), fork);
    assert_eq!(Target::pick(None, "ed"), fork);
}

#[tokio::test]
async fn nothing_is_written_without_a_fork_the_app_can_push_to() {
    let (result, log) = run_fork(Mock {
        fork: Fork::Missing,
        ..Default::default()
    })
    .await;
    assert_eq!(
        result,
        Err(Refused::NoFork {
            fork: "ed/this-week-in-rust".into(),
            missing: vec![format!(
                "no fork of {} at ed/this-week-in-rust",
                github::repo()
            )],
        })
    );
    assert!(writes(&log).is_empty(), "{log:?}");
}

#[test]
fn a_merged_in_pr_may_only_add_its_own_links() {
    let keys = ["a.dev/x".to_string()];
    let only =
        "@@ -3,0 +4,2 @@ ### Research\n+* [A](https://a.dev/x)\n+\n\\ No newline at end of file";
    assert!(only_adds_links(only, &keys));
    // The same link with tracking noise is still that link.
    assert!(only_adds_links(
        "+* [A](https://a.dev/x?utm_source=s)",
        &keys
    ));
    assert!(only_adds_links("+  * [A](https://a.dev/x)", &keys));
    assert!(!only_adds_links("+* [B](https://b.dev/)", &keys));
    assert!(!only_adds_links(
        "+* [A](https://a.dev/x)\n+Some event text",
        &keys
    ));
    assert!(!only_adds_links("-* [Old](https://old.dev/)", &keys));
    assert!(only_adds_links("@@ -5 +5,0 @@\n-", &keys));
}

#[test]
fn already_matching_file_needs_no_commit() {
    let mut snap = snapshot();
    snap.links.retain(|l| l.source == Source::Item(1));
    let base = snap.apply(BASE).unwrap();
    snap.known.remove("denied.example/x");
    assert_eq!(plan(&base, &snap).unwrap(), base);
}

#[test]
fn preview_page_shows_diff_merges_and_approvals() {
    let snap = snapshot();
    let me = db::User {
        id: 1,
        github_login: "ed".into(),
        role: db::Role::Editor,
    };
    let page = PreviewPage {
        me,
        number: Some(682),
        recorded: None,
        blocked: None,
        preview: Some(Preview {
            fork: None,
            fingerprint: "0123456789abcdef".into(),
            branch: snap.branch(),
            branch_exists: false,
            default_branch: "main".into(),
            open_pr: None,
            diff: diff(&["## A\n", "* <old>\n"], &["## A\n", "* new\n"]),
            message: "Community updates for issue 682\n\nMerges contributor PRs:\n- #101 (alice)"
                .into(),
            merged: vec![Merged {
                number: 101,
                login: "alice".into(),
                head: OID_ALICE.into(),
            }],
            skipped: vec![Skipped {
                number: 102,
                why: "it changes files outside draft/".into(),
            }],
            unvoted: snap.unapproved().cloned().collect(),
        }),
    };
    let html = page.render().unwrap();
    assert!(
        html.contains(r#"<span class="del">- * &#60;old&#62;</span>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="add">+ * new</span>"#),
        "{html}"
    );
    assert!(html.contains("merges 1 PR<"), "{html}");
    assert!(html.contains("- #101 (alice)"), "{html}");
    assert!(html.contains("it changes files outside draft/"), "{html}");
    assert!(html.contains("3 links nobody voted on"), "{html}");
    assert!(
        html.contains(r#"name="fingerprint" value="0123456789abcdef""#),
        "{html}"
    );
}

#[test]
fn diff_marks_added_and_removed_lines() {
    let d = diff(&["a\n", "b\n", "c\n"], &["a\n", "c\n", "d\n"]);
    let got: Vec<String> = d.iter().map(|l| format!("{}{}", l.sign, l.text)).collect();
    assert_eq!(got, [" a", "-b", " c", "+d"]);
}

#[test]
fn diff_keeps_context_around_changes_only() {
    let a: Vec<String> = (0..20).map(|i| format!("{i}\n")).collect();
    let mut b = a.clone();
    b[10] = "ten\n".into();
    let a: Vec<&str> = a.iter().map(String::as_str).collect();
    let b: Vec<&str> = b.iter().map(String::as_str).collect();
    let got: Vec<String> = around_changes(diff(&a, &b))
        .iter()
        .map(|l| format!("{}{}", l.sign, l.text))
        .collect();
    assert_eq!(
        got,
        [
            "…7 unchanged lines",
            " 7",
            " 8",
            " 9",
            "-10",
            "+ten",
            " 11",
            " 12",
            " 13",
            "…6 unchanged lines"
        ]
    );
}

#[test]
fn purpose_round_trips_and_rejects_garbage() {
    let p = Pending {
        issue_id: 7,
        fingerprint: 0x0123_4567_89ab_cdef,
    };
    assert_eq!(Pending::parse(&p.purpose()), Some(p));
    for bad in [
        "section-pr:7",
        "section-pr:0:0123456789abcdef",
        "section-pr:7:0123",
        "section-pr:7:0123456789abcdeg",
        "close-pr:7:0123456789abcdef",
    ] {
        assert_eq!(Pending::parse(bad), None, "{bad}");
    }
}

#[test]
fn a_saved_read_time_only_counts_for_its_own_push() {
    let at = chrono::Utc::now();
    let saved = taken_value("c1", at);
    assert_eq!(taken_at(&saved, "c1"), Some(at));
    assert_eq!(taken_at(&saved, "c2"), None);
    assert_eq!(taken_at("c1", "c1"), None);
}
