//! Every change twix makes on GitHub, and nothing else can make one: outside this module the
//! `github` helpers only send GETs and one fixed GraphQL read. Each write carries the signed-in
//! editor's own token.

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Auth, Pr, build, net, send};

/// No redirects, so a write never lands anywhere but the URL that was checked.
pub fn client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("twix")
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
}

/// Writes to one repo (`owner/name`) with one editor's token.
pub struct Writer<'a> {
    pub http: &'a reqwest::Client,
    pub api: &'a str,
    pub repo: &'a str,
    pub token: &'a str,
}

impl Writer<'_> {
    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: &Value,
    ) -> Result<reqwest::Response, String> {
        let url = format!("{}/repos/{}/{path}", self.api, self.repo);
        send(build(self.http, method, &url, Auth::User(self.token)).json(body)).await
    }

    async fn sha(&self, path: &str, body: &Value) -> Result<String, String> {
        #[derive(Deserialize)]
        struct Created {
            sha: String,
        }
        let res = self.send(reqwest::Method::POST, path, body).await?;
        // Text first, so a dropped connection keeps its own error.
        let text = res.text().await.map_err(net)?;
        serde_json::from_str::<Created>(&text)
            .map(|c| c.sha)
            .map_err(|_| "GitHub's answer has no sha".to_string())
    }

    /// A tree that is `base_tree` with `path` set to `content`; its sha.
    pub async fn create_tree(
        &self,
        base_tree: &str,
        path: &str,
        content: &str,
    ) -> Result<String, String> {
        let entry = json!({ "path": path, "mode": "100644", "type": "blob", "content": content });
        self.sha(
            "git/trees",
            &json!({ "base_tree": base_tree, "tree": [entry] }),
        )
        .await
    }

    /// A commit as the editor; its sha.
    pub async fn create_commit(
        &self,
        message: &str,
        tree: &str,
        parents: &[&str],
    ) -> Result<String, String> {
        let body = json!({ "message": message, "tree": tree, "parents": parents });
        self.sha("git/commits", &body).await
    }

    /// A new branch at `sha`.
    pub async fn create_branch(&self, branch: &str, sha: &str) -> Result<(), String> {
        let body = json!({ "ref": format!("refs/heads/{branch}"), "sha": sha });
        self.send(reqwest::Method::POST, "git/refs", &body).await?;
        Ok(())
    }

    /// Moves an existing branch to `sha`, even if that drops commits.
    pub async fn force_branch(&self, branch: &str, sha: &str) -> Result<(), String> {
        let path = format!("git/refs/heads/{branch}");
        let body = json!({ "sha": sha, "force": true });
        self.send(reqwest::Method::PATCH, &path, &body).await?;
        Ok(())
    }

    /// Opens a PR from `head` into `base`.
    pub async fn open_pr(
        &self,
        title: &str,
        head: &str,
        base: &str,
        body: &str,
    ) -> Result<Pr, String> {
        let body = json!({ "title": title, "head": head, "base": base, "body": body });
        let res = self.send(reqwest::Method::POST, "pulls", &body).await?;
        // Text first: serde's message says what's missing, reqwest's only that decoding failed.
        let text = res.text().await.map_err(net)?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }

    /// A comment on issue or PR `number`. Its URL, or None when it posted but the answer didn't
    /// parse.
    pub async fn comment(&self, number: i32, text: &str) -> Result<Option<String>, String> {
        #[derive(Deserialize)]
        struct Posted {
            html_url: String,
        }
        let path = format!("issues/{number}/comments");
        let res = self
            .send(reqwest::Method::POST, &path, &json!({ "body": text }))
            .await?;
        Ok(res.json::<Posted>().await.ok().map(|p| p.html_url))
    }

    /// Closes PR `number` without merging.
    pub async fn close_pr(&self, number: i32) -> Result<(), String> {
        let path = format!("pulls/{number}");
        self.send(reqwest::Method::PATCH, &path, &json!({ "state": "closed" }))
            .await?;
        Ok(())
    }
}
