//! Shared by the two GitHub writes, `close_pr` and `section_pr`: one run at a time, and the
//! result page.

use std::{
    collections::BTreeSet,
    sync::{Mutex, PoisonError},
};

use askama::Template;

use crate::db;

/// We run a single process, so this is enough to stop a double submit from writing twice.
static RUNNING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Held while a write runs; another `take` of the same key fails until it's dropped.
pub struct Claim(String);

impl Claim {
    pub fn take(key: String) -> Option<Self> {
        RUNNING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone())
            .then_some(Self(key))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        RUNNING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

#[derive(Template)]
#[template(path = "github_write_done.html")]
pub struct Done {
    pub me: db::User,
    /// "PR #42" or "Section PR".
    pub heading: String,
    /// "ok", "warn" or "error": the notice style.
    pub tone: &'static str,
    pub message: String,
    /// (url, text) of what to look at on GitHub.
    pub links: Vec<(String, String)>,
    /// Where "Back to the draft" goes.
    pub back: &'static str,
}

impl Done {
    /// The message split around its first "#N" that matches a PR link, so the page can link it.
    pub fn message_parts(&self) -> (&str, Option<(&str, &str)>, &str) {
        for (url, _) in &self.links {
            let Some((_, n)) = url.rsplit_once("/pull/") else {
                continue;
            };
            let token = format!("#{n}");
            if let Some(at) = self.message.find(&token) {
                let end = at + token.len();
                return (
                    &self.message[..at],
                    Some((&self.message[at..end], url.as_str())),
                    &self.message[end..],
                );
            }
        }
        (&self.message, None, "")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done(message: &str, links: &[&str]) -> Done {
        Done {
            me: db::User {
                id: 1,
                github_login: "ed".into(),
                role: db::Role::Editor,
            },
            heading: String::new(),
            tone: "ok",
            message: message.into(),
            links: links.iter().map(|u| ((*u).into(), String::new())).collect(),
            back: "/",
        }
    }

    #[test]
    fn message_links_the_pr_number() {
        let d = done(
            "Opened PR #369 with 2 commits.",
            &["https://github.com/o/r/pull/369"],
        );
        assert_eq!(
            d.message_parts(),
            (
                "Opened PR ",
                Some(("#369", "https://github.com/o/r/pull/369")),
                " with 2 commits."
            )
        );
        let plain = done("Nothing happened.", &[]);
        assert_eq!(plain.message_parts(), ("Nothing happened.", None, ""));
    }
}
