//! git against a bare clone of the TWIR repo: PR heads are fetched, never checked out, and only
//! the lines their commits added are read (see `added_links`).

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
};

use crate::twir;

/// The full PR fetch takes a few minutes; past this something is stuck.
const GIT_TIMEOUT: Duration = Duration::from_mins(15);

/// Commits adding more links than this are editors compiling links, not contributor
/// submissions (1–3 links per commit covers ~90% of those). Kept only for draft/ files, as
/// "editor-added"; bulk additions to content/ are publishing.
const MAX_LINKS_PER_COMMIT: usize = 5;

pub(crate) fn repo_url() -> String {
    format!("https://github.com/{}.git", crate::github::repo())
}

/// git sharing the pod's memory limit: one pack thread and small caches; stalled transfers
/// abort instead of hanging, and git never waits for credentials.
fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "pack.threads=1",
        "-c",
        "core.deltaBaseCacheLimit=16m",
        "-c",
        "pack.windowMemory=32m",
        "-c",
        "http.lowSpeedLimit=1000",
        "-c",
        "http.lowSpeedTime=60",
    ])
    .arg("-C")
    .arg(dir)
    .env("GIT_TERMINAL_PROMPT", "0")
    .kill_on_drop(true);
    cmd
}

pub(crate) async fn git(dir: &Path, args: &[&str]) -> Result<()> {
    git_output(dir, args).await.map(drop)
}

pub(crate) async fn git_output(dir: &Path, args: &[&str]) -> Result<String> {
    let out = tokio::time::timeout(GIT_TIMEOUT, git_command(dir).args(args).output())
        .await
        .with_context(|| format!("git {} timed out", args.first().unwrap_or(&"")))?
        .context("running git")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub(crate) async fn init_bare(dir: &Path) -> Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    git(dir, &["init", "--bare", "-q"]).await?;
    // Lets diff hunk headers name the markdown section a line was added to (see added_links).
    tokio::fs::write(dir.join("info/attributes"), "*.md diff=twir\n").await?;
    Ok(())
}

pub(crate) struct AddedLink {
    pub title: String,
    pub url: String,
    pub tags: String,
    /// The heading it was added under, as written.
    pub section: String,
    /// File name it was added to, e.g. "2026-12-16-this-week-in-rust.md".
    pub file: String,
}

/// Per commit: the links it added and whether it was a bulk commit.
pub(crate) type Added = HashMap<String, (Vec<AddedLink>, bool)>;

/// The links each commit added to an issue, and whether it was a bulk commit. A merge commit
/// shows nothing unless `first_parent`, which diffs it against its first parent: right for a
/// section commit on top of main, wrong for a contributor merging main into their branch.
pub(crate) async fn added_links(
    dir: &Path,
    oids: &[&str],
    sections: &HashSet<String>,
    first_parent: bool,
) -> Result<Added> {
    let merges = if first_parent {
        "--diff-merges=first-parent"
    } else {
        "--diff-merges=off"
    };
    let mut child = git_command(dir)
        .args([
            "-c",
            "diff.twir.xfuncname=^#{1,4} .*$",
            "log",
            "--no-walk=unsorted",
            "--ignore-missing",
            "--stdin",
            merges,
            "-p",
            "-U0",
            "--no-color",
            "--no-renames",
            "--format=%x00%H",
            "--",
            "content",
            "draft",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("running git log")?;

    // Write the revisions concurrently with reading, or a full stdout pipe would deadlock.
    let mut stdin = child.stdin.take().context("git stdin")?;
    let input: String = oids.iter().map(|o| format!("{o}\n")).collect();
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(input.as_bytes()).await;
    });

    // kill_on_drop stops git when the timeout drops this future.
    let read = async {
        let mut parser = LogParser::new(sections);
        // Diffs may contain non-UTF-8 bytes; one bad line mustn't abort the whole scan.
        let mut reader = BufReader::new(child.stdout.take().context("git stdout")?);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if reader.read_until(b'\n', &mut buf).await? == 0 {
                break;
            }
            parser.line(&String::from_utf8_lossy(&buf));
        }
        let out = parser.finish();
        let _ = writer.await;
        let status = child.wait().await?;
        if !status.success() {
            bail!("git log failed ({status})");
        }
        anyhow::Ok(out)
    };
    let out = tokio::time::timeout(GIT_TIMEOUT, read)
        .await
        .context("git log timed out")??;
    Ok(out)
}

/// Reads `added_links`' `git log -p -U0` output one line at a time, so it can stream.
struct LogParser<'a> {
    sections: &'a HashSet<String>,
    out: Added,
    commit: CommitDiff,
    in_draft: bool,
    file: String,
    in_community: bool,
    section: String,
}

impl<'a> LogParser<'a> {
    fn new(sections: &'a HashSet<String>) -> Self {
        Self {
            sections,
            out: HashMap::new(),
            commit: CommitDiff::default(),
            in_draft: false,
            file: String::new(),
            in_community: false,
            section: String::new(),
        }
    }

    fn line(&mut self, line: &str) {
        let line = line.trim_end_matches(['\n', '\r']);
        if let Some(oid) = line.strip_prefix('\0') {
            std::mem::take(&mut self.commit).finish(&mut self.out);
            self.commit.oid = oid.trim().to_string();
        } else if let Some(path) = line.strip_prefix("+++ ") {
            self.in_draft = path.starts_with("b/draft/");
            self.file = path.rsplit('/').next().unwrap_or_default().to_string();
        } else if let Some(hunk) = line.strip_prefix("@@ ") {
            // "@@ -52,0 +53,2 @@ ### Observations/Thoughts": events, jobs etc. are other sections.
            let heading = hunk.split_once("@@").map_or("", |(_, h)| h);
            self.section = heading.trim().trim_start_matches('#').trim().to_string();
            self.in_community = self.sections.contains(&self.section.to_lowercase());
        } else if let Some(added) = line.strip_prefix('+')
            && self.in_community
            && let Some((tags, title, url)) = twir::list_item(added.trim_start())
        {
            let link = AddedLink {
                title,
                url,
                tags,
                section: self.section.clone(),
                file: self.file.clone(),
            };
            self.commit.links.push((link, self.in_draft));
        }
    }

    fn finish(mut self) -> Added {
        self.commit.finish(&mut self.out);
        self.out
    }
}

#[derive(Default)]
struct CommitDiff {
    oid: String,
    /// (link, added to a draft/ file)
    links: Vec<(AddedLink, bool)>,
}

impl CommitDiff {
    fn finish(self, out: &mut Added) {
        if self.oid.is_empty() || self.links.is_empty() {
            return;
        }
        let bulk = self.links.len() > MAX_LINKS_PER_COMMIT;
        let links: Vec<_> = self
            .links
            .into_iter()
            .filter(|(_, draft)| !bulk || *draft)
            .map(|(link, _)| link)
            .collect();
        if !links.is_empty() {
            out.insert(self.oid, (links, bulk));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs git in `dir` with a fixed identity; its trimmed stdout.
    fn sh(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t.dev", "-C"])
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    #[tokio::test]
    async fn a_merge_commit_shows_its_links_only_against_its_first_parent() {
        let dir = std::env::temp_dir().join(format!("twix-git-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("draft")).unwrap();
        sh(&dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join(".git/info/attributes"), "*.md diff=twir\n").unwrap();
        let file = dir.join("draft/x.md");
        let head = "## Updates from Rust Community\n\n### Observations/Thoughts\n";
        std::fs::write(&file, head).unwrap();
        sh(&dir, &["add", "."]);
        sh(&dir, &["commit", "-q", "-m", "base"]);
        let main = sh(&dir, &["rev-parse", "HEAD"]);
        sh(&dir, &["checkout", "-q", "-b", "contrib"]);
        std::fs::write(&file, format!("{head}* [A](https://a.dev/)\n")).unwrap();
        sh(&dir, &["commit", "-q", "-am", "add A"]);
        let contrib = sh(&dir, &["rev-parse", "HEAD"]);
        // The section commit: main and the contributor's head as parents, its own tree.
        std::fs::write(
            &file,
            format!("{head}* [A](https://a.dev/)\n* [B](https://b.dev/)\n"),
        )
        .unwrap();
        sh(&dir, &["add", "."]);
        let tree = sh(&dir, &["write-tree"]);
        let merge = sh(
            &dir,
            &[
                "commit-tree",
                &tree,
                "-p",
                &main,
                "-p",
                &contrib,
                "-m",
                "section",
            ],
        );
        let sections = ["observations/thoughts".to_string()].into();

        let plain = added_links(&dir, &[&merge], &sections, false)
            .await
            .unwrap();
        assert!(plain.get(&merge).is_none_or(|(l, _)| l.is_empty()));
        let first = added_links(&dir, &[&merge], &sections, true).await.unwrap();
        let urls: Vec<&str> = first[&merge].0.iter().map(|l| l.url.as_str()).collect();
        assert_eq!(urls, ["https://a.dev/", "https://b.dev/"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What `added_links` returns for this `git log` output.
    fn parse(log: &str) -> Added {
        let sections = ["observations/thoughts", "updates from rust community"]
            .map(String::from)
            .into();
        let mut parser = LogParser::new(&sections);
        for line in log.split_inclusive('\n') {
            parser.line(line);
        }
        parser.finish()
    }

    fn urls(added: &Added, oid: &str) -> (Vec<String>, bool) {
        let (links, bulk) = &added[oid];
        (links.iter().map(|l| l.url.clone()).collect(), *bulk)
    }

    /// `n` link lines for a hunk adding `n` lines.
    fn link_lines(prefix: &str, n: usize) -> String {
        (1..=n)
            .map(|i| format!("+* [{prefix} {i}](https://{prefix}.example/{i})\n"))
            .collect()
    }

    #[test]
    fn reads_links_added_under_community_headings() {
        let log = "\0aaaa

diff --git a/draft/2026-12-16-this-week-in-rust.md b/draft/2026-12-16-this-week-in-rust.md
index 6703aba..aeb6310 100644
--- a/draft/2026-12-16-this-week-in-rust.md
+++ b/draft/2026-12-16-this-week-in-rust.md
@@ -7,0 +8 @@ ### Observations/Thoughts
+* [video] [New post](https://blog.example/new)
@@ -11,0 +13 @@ ## Call for Participation
+* [Other CFP](https://cfp.example/2)
\0bbbb

diff --git a/draft/2026-12-23-this-week-in-rust.md b/draft/2026-12-23-this-week-in-rust.md
new file mode 100644
index 0000000..6703aba
--- /dev/null
+++ b/draft/2026-12-23-this-week-in-rust.md
@@ -0,0 +1,3 @@
+## Updates from Rust Community
+
+* [Before any heading context](https://new-file.example/)
";
        let added = parse(log);
        let (links, bulk) = &added["aaaa"];
        assert!(!bulk);
        let [link] = &links[..] else {
            panic!("only the community link counts")
        };
        assert_eq!(link.url, "https://blog.example/new");
        assert_eq!(link.title, "New post");
        assert_eq!(link.tags, "[video]");
        assert_eq!(link.section, "Observations/Thoughts");
        assert_eq!(link.file, "2026-12-16-this-week-in-rust.md");
        // A new file's single hunk has no heading above it.
        assert!(!added.contains_key("bbbb"));
    }

    #[test]
    fn bulk_commits_keep_only_their_draft_links() {
        let content = "--- a/content/2026-12-09-this-week-in-rust.md
+++ b/content/2026-12-09-this-week-in-rust.md
";
        let draft = "--- a/draft/2026-12-16-this-week-in-rust.md
+++ b/draft/2026-12-16-this-week-in-rust.md
";
        let hunk = |n| format!("@@ -40,0 +41,{n} @@ ## Updates from Rust Community\n");
        let log = format!(
            // Few links in content/: a contributor's submission, kept.
            "\0small\n\n{content}{}{}\
             \0mixed\n\n{content}{}{}{draft}{}{}\
             \0publish\n\n{content}{}{}",
            hunk(2),
            link_lines("small", 2),
            hunk(4),
            link_lines("content", 4),
            hunk(2),
            link_lines("draft", 2),
            hunk(6),
            link_lines("publish", 6),
        );
        let added = parse(&log);
        assert_eq!(
            urls(&added, "small"),
            (
                vec![
                    "https://small.example/1".into(),
                    "https://small.example/2".into()
                ],
                false
            )
        );
        // Six links in all: bulk, and only the two added to draft/ stay.
        assert_eq!(
            urls(&added, "mixed"),
            (
                vec![
                    "https://draft.example/1".into(),
                    "https://draft.example/2".into()
                ],
                true
            )
        );
        // Bulk and nothing in draft/: publishing an issue, not a submission.
        assert!(!added.contains_key("publish"));
    }

    #[test]
    fn five_links_are_not_bulk() {
        let log = format!(
            "\0five\n\n+++ b/content/x.md\n@@ -1,0 +2,5 @@ ### Observations/Thoughts\n{}",
            link_lines("five", MAX_LINKS_PER_COMMIT)
        );
        assert_eq!(urls(&parse(&log), "five").0.len(), MAX_LINKS_PER_COMMIT);
    }
}
