//! View helpers shared by the pages.

use anyhow::Result;
use diesel_async::AsyncPgConnection;

use crate::store::{self, Stats, StatsBy};

/// Postgres text can't hold NUL, and a line break would add lines to the draft markdown.
pub fn storable(s: &str) -> bool {
    !s.contains(['\0', '\n', '\r'])
}

/// Track record of a domain or author, e.g. "42 published, last #681 · 1 denied".
pub struct Record {
    pub published: i64,
    /// Links to the most recent issue that published one.
    pub last: Option<IssueLink>,
    pub others: String,
    /// Rendered on its own so it can stand out.
    pub rejected: i64,
}

pub fn record(s: Option<&Stats>, exclude_draft: i64) -> Record {
    let Some(s) = s else {
        return Record {
            published: 0,
            last: None,
            others: String::new(),
            rejected: 0,
        };
    };
    let mut others = Vec::new();
    if s.denied > 0 {
        others.push(format!("{} denied", s.denied));
    }
    let in_draft = s.in_draft - exclude_draft;
    if in_draft > 0 {
        others.push(format!("{in_draft} in the draft"));
    }
    Record {
        published: s.published,
        last: match (s.last_number, s.last_issue_id, s.last_item_id) {
            (Some(n), Some(issue), Some(item)) => Some(IssueLink {
                label: format!("#{n}"),
                url: item_link(issue, item, None),
            }),
            _ => None,
        },
        others: others.join(" · "),
        rejected: s.rejected,
    }
}

/// Records of one link's domain and, if known, its author.
pub async fn records(
    conn: &mut AsyncPgConnection,
    domain: &str,
    author: Option<&str>,
    exclude_draft: i64,
) -> Result<(Record, Option<Record>)> {
    let domain_stats = store::stats(conn, StatsBy::Domain, &[domain.to_string()]).await?;
    let author_record = match author {
        Some(a) => {
            let s = store::stats(conn, StatsBy::Author, &[a.to_string()]).await?;
            Some(record(s.get(a), exclude_draft))
        }
        None => None,
    };
    Ok((
        record(domain_stats.get(domain), exclude_draft),
        author_record,
    ))
}

pub fn issue_label(number: Option<i32>, date: chrono::NaiveDate) -> String {
    match number {
        Some(n) => format!("#{n} ({date})"),
        None => date.to_string(),
    }
}

/// Where an item lives in twix, highlighted via its anchor: the draft list for the current
/// draft, the issue page otherwise.
pub fn item_link(issue_id: i32, item_id: i32, draft_id: Option<i32>) -> String {
    if Some(issue_id) == draft_id {
        format!("/community#item-{item_id}")
    } else {
        format!("/community/issues/{issue_id}#item-{item_id}")
    }
}

/// The live issue on this-week-in-rust.org.
pub fn published_url(date: chrono::NaiveDate, number: i32) -> String {
    format!(
        "https://this-week-in-rust.org/blog/{}/this-week-in-rust-{number}/",
        date.format("%Y/%m/%d")
    )
}

#[derive(Clone)]
pub struct IssueLink {
    pub label: String,
    pub url: String,
}

/// CSS class for the share of PR proposals that got published: green from 99%, orange below.
#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "askama passes template arguments by reference"
)]
pub fn rate_class(published: &i64, rejected: &i64) -> &'static str {
    if published * 100 >= (published + rejected) * 99 {
        "rate-ok"
    } else {
        "rate-mixed"
    }
}

/// A filter tab with its count, rendered by `m::tabs`.
pub struct Tab {
    pub label: &'static str,
    pub href: String,
    pub count: usize,
    pub active: bool,
}
