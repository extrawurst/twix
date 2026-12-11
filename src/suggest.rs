//! Category suggestion for a submitted link: history first, then keywords.

use anyhow::Result;
use diesel_async::AsyncPgConnection;

use crate::store::{self, StatsBy};

pub struct Suggestion {
    pub category: &'static str,
    pub reason: String,
}

/// Where most earlier links of the author, then the domain, went. Falls back to keywords.
pub async fn suggest(
    conn: &mut AsyncPgConnection,
    author: Option<&str>,
    domain: &str,
    title: &str,
    url: &str,
) -> Result<Suggestion> {
    let sources = author
        .map(|a| (StatsBy::Author, a, format!("@{a}")))
        .into_iter()
        .chain([(StatsBy::Domain, domain, domain.to_string())]);
    for (by, key, label) in sources {
        let counts = store::category_counts(conn, by, key).await?;
        let total: i64 = counts.iter().map(|(_, n)| n).sum();
        if let Some((category, n)) = counts.first()
            && n * 2 >= total
            && let Some(category) = crate::twir::CATEGORIES.iter().find(|c| *c == category)
        {
            return Ok(Suggestion {
                category,
                reason: format!("{n} of {total} earlier links from {label}"),
            });
        }
    }
    Ok(from_keywords(title, url))
}

#[rustfmt::skip]
const KEYWORDS: &[(&str, &[&str])] = &[
    ("Research", &["arxiv.org", "paper", ".pdf", "acm.org", "usenix", "research"]),
    ("Newsletters", &["newsletter", "this week in", "this month in", "weekly", "issue #"]),
    ("Project/Tooling Updates", &["release", "announcing", "changelog", "introducing", "version"]),
    ("Rust Walkthroughs", &["how to", "tutorial", "guide", "building", "implementing", "part ", "writing a", "step by step"]),
];

fn from_keywords(title: &str, url: &str) -> Suggestion {
    let text = format!("{} {}", title.to_lowercase(), url.to_lowercase());
    for (category, words) in KEYWORDS {
        if let Some(word) = words.iter().find(|w| text.contains(*w)) {
            return Suggestion {
                category,
                reason: format!("mentions “{}”", word.trim()),
            };
        }
    }
    Suggestion {
        category: "Observations/Thoughts",
        reason: "default".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords() {
        let cat = |t: &str, u: &str| from_keywords(t, u).category;
        assert_eq!(cat("A paper on borrowck", "https://x.org"), "Research");
        assert_eq!(
            cat("Announcing foo 1.0", "https://x.org"),
            "Project/Tooling Updates"
        );
        assert_eq!(
            cat("How to write a parser", "https://x.org"),
            "Rust Walkthroughs"
        );
        assert_eq!(
            cat("The Embedded Rustacean Issue #86", "https://x.org"),
            "Newsletters"
        );
        assert_eq!(
            cat("Some thoughts", "https://x.org"),
            "Observations/Thoughts"
        );
    }
}
