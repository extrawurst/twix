//! The section as it would land in the draft file, and which contributor PRs it can merge in.

use super::{open::Refused, snapshot::Snapshot};
use crate::{links, twir};

/// An open contributor PR merged into the section commit, with its head as a parent.
#[derive(Debug, Clone, PartialEq)]
pub struct Merged {
    pub number: i32,
    pub login: String,
    pub head: String,
}

/// An open contributor PR that isn't merged in, and why: it's left to close by hand.
#[derive(Debug, Clone, PartialEq)]
pub struct Skipped {
    pub number: i32,
    pub why: String,
}

/// The final file, once the default branch's draft has only links twix knows.
pub(super) fn plan(base: &str, snap: &Snapshot) -> Result<String, Refused> {
    let lines: Vec<&str> = base.split_inclusive('\n').collect();
    if twir::community_section(&lines).is_none() {
        return Err(Refused::NoSection);
    }
    let unknown: Vec<String> = twir::parse(base)
        .items
        .into_iter()
        .filter(|item| !links::parse(&item.url).is_some_and(|l| snap.known.contains(&l.key)))
        .map(|item| item.url)
        .collect();
    if !unknown.is_empty() {
        return Err(Refused::UnknownLinks(unknown));
    }
    snap.apply(base).ok_or(Refused::NoSection)
}

/// A PR's diff of the draft only adds list items with these links, and blank lines.
pub(super) fn only_adds_links(patch: &str, keys: &[String]) -> bool {
    patch.lines().all(|line| match line.split_at_checked(1) {
        Some(("+", added)) => {
            added.trim().is_empty()
                || twir::list_item(added.trim_start())
                    .and_then(|(_, _, url)| links::parse(&url))
                    .is_some_and(|l| keys.contains(&l.key))
        }
        Some(("-", removed)) => removed.trim().is_empty(),
        _ => true,
    })
}

pub(super) fn mentions_twix(s: &str) -> bool {
    s.to_lowercase().contains("twix")
}
