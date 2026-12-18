//! Markdown for the "Updates from Rust Community" section, in the this-week-in-rust repo's format.

use askama::Template;
use axum::{
    extract::State,
    http::header,
    response::{IntoResponse, Response},
};

use crate::{
    AppError, AppState, auth::SignedIn, db, page, pages::view::issue_label, prs::section_pr, store,
    twir::CATEGORIES,
};

pub struct Entry<'a> {
    pub category: &'a str,
    pub tags: &'a str,
    pub title: &'a str,
    pub url: &'a str,
}

/// (category, line) per entry: known categories in the repo's order, then any legacy ones;
/// entries keep their given order within a category.
pub fn lines<'a>(entries: &[Entry<'a>]) -> Vec<(&'a str, String)> {
    let mut order: Vec<&str> = CATEGORIES.to_vec();
    for e in entries {
        if !order.contains(&e.category) {
            order.push(e.category);
        }
    }
    order
        .into_iter()
        .flat_map(|cat| {
            entries
                .iter()
                .filter(move |e| e.category == cat)
                .map(move |e| (e.category, line(e)))
        })
        .collect()
}

pub fn render(entries: &[Entry<'_>]) -> String {
    let mut out = String::new();
    let mut last = None;
    for (cat, l) in lines(entries) {
        if last != Some(cat) {
            if last.is_some() {
                out.push('\n');
            }
            out.push_str(&format!("### {cat}\n"));
            last = Some(cat);
        }
        out.push_str(&l);
        out.push('\n');
    }
    out
}

/// One link as the repo writes it, e.g. `* [video] [Title](https://…)`.
pub fn line(e: &Entry<'_>) -> String {
    let tags = if e.tags.is_empty() {
        String::new()
    } else {
        format!("{} ", e.tags)
    };
    format!("* {tags}[{}]({})", escape(e.title), url_text(e.url))
}

/// Spaces, and parentheses unless balanced, would end the link early when parsed back.
fn url_text(url: &str) -> String {
    let url = url.replace(' ', "%20");
    if url.matches('(').count() == url.matches(')').count() {
        url
    } else {
        url.replace('(', "%28").replace(')', "%29")
    }
}

/// Unbalanced brackets in a title would break the link syntax; `twir` parses this back.
fn escape(title: &str) -> String {
    title
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
}

/// A piece of a markdown line and its CSS class, for display only.
#[derive(Debug, PartialEq)]
pub struct Span<'a> {
    pub class: &'static str,
    pub text: &'a str,
}

/// Splits the export's markdown for coloring: headings, tags, titles and URLs.
/// Lines it doesn't recognize stay one plain span, so nothing is ever lost.
pub fn highlight(md: &str) -> Vec<Vec<Span<'_>>> {
    let span = |class, text| Span { class, text };
    md.lines()
        .map(|l| {
            if l.starts_with('#') {
                return vec![span("md-h", l)];
            }
            let Some(mut rest) = l.strip_prefix("* ") else {
                return vec![span("", l)];
            };
            let mut out = vec![span("md-p", "* ")];
            // Tags like `[video] ` come before the link and aren't followed by `(`.
            while let Some(end) = rest.find("] ").filter(|_| rest.starts_with('[')) {
                if rest[..end].contains(['(', '\\']) || rest[end + 2..].is_empty() {
                    break;
                }
                out.push(span("md-tag", &rest[..end + 2]));
                rest = &rest[end + 2..];
            }
            match (
                rest.rfind("]("),
                rest.starts_with('[') && rest.ends_with(')'),
            ) {
                (Some(mid), true) if mid > 0 => out.extend([
                    span("md-p", "["),
                    span("md-title", &rest[1..mid]),
                    span("md-p", "]("),
                    span("md-url", &rest[mid + 2..rest.len() - 1]),
                    span("md-p", ")"),
                ]),
                _ => out.push(span("", rest)),
            }
            out
        })
        .collect()
}

#[derive(Template)]
#[template(path = "export.html")]
struct ExportPage {
    me: db::User,
    issue: Option<String>,
    markdown: String,
    included: usize,
    /// Included without anyone's ✓.
    unvoted: usize,
    denied: usize,
    /// Included from contributor PRs that are still open.
    from_prs: usize,
}

/// The export of the current draft, as `me` sees it.
async fn build(state: &AppState, me: db::User) -> Result<ExportPage, AppError> {
    let mut conn = state.pool.get().await?;
    let Some(draft) = store::current_draft(&mut conn).await? else {
        return Ok(ExportPage {
            me,
            issue: None,
            markdown: String::new(),
            included: 0,
            unvoted: 0,
            denied: 0,
            from_prs: 0,
        });
    };
    let c = section_pr::collect(&mut conn, draft.id, me.id).await?;
    let entries: Vec<Entry<'_>> = c.links.iter().map(section_pr::Link::entry).collect();
    Ok(ExportPage {
        issue: Some(issue_label(draft.number, draft.date)),
        markdown: render(&entries),
        included: c.links.len(),
        unvoted: c.links.iter().filter(|l| !l.approved).count(),
        denied: c.denied,
        from_prs: c
            .links
            .iter()
            .filter(|l| matches!(l.source, section_pr::Source::PrLink(_)))
            .count(),
        me,
    })
}

pub async fn show(
    State(state): State<AppState>,
    SignedIn(me): SignedIn,
) -> Result<Response, AppError> {
    Ok(page(build(&state, me).await?))
}

pub async fn raw(
    State(state): State<AppState>,
    SignedIn(me): SignedIn,
) -> Result<Response, AppError> {
    let markdown = build(&state, me).await?.markdown;
    Ok((
        [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
        markdown,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_text_keeps_links_parseable() {
        assert_eq!(url_text("https://x.dev/a b"), "https://x.dev/a%20b");
        assert_eq!(
            url_text("https://en.wikipedia.org/wiki/Rust_(language)"),
            "https://en.wikipedia.org/wiki/Rust_(language)"
        );
        assert_eq!(url_text("https://x.dev/a(b"), "https://x.dev/a%28b");
        assert_eq!(url_text("https://x.dev/a)b"), "https://x.dev/a%29b");
    }

    #[test]
    fn highlight_keeps_every_character() {
        let md = "### Rust Walkthroughs\n* [video] [A \\] B](https://x.dev/a)\n* [Plain](https://y.dev)\nodd line\n";
        let lines = highlight(md);
        let joined: Vec<String> = lines
            .iter()
            .map(|l| l.iter().map(|s| s.text).collect())
            .collect();
        assert_eq!(joined.join("\n") + "\n", md);
        let classes: Vec<_> = lines[1].iter().map(|s| (s.class, s.text)).collect();
        assert_eq!(
            classes,
            [
                ("md-p", "* "),
                ("md-tag", "[video] "),
                ("md-p", "["),
                ("md-title", "A \\] B"),
                ("md-p", "]("),
                ("md-url", "https://x.dev/a"),
                ("md-p", ")"),
            ]
        );
        assert_eq!(lines[0][0].class, "md-h");
        assert_eq!(lines[3][0].class, "");
    }

    #[test]
    fn renders_repo_format() {
        let e = |category, tags, title, url| Entry {
            category,
            tags,
            title,
            url,
        };
        let md = render(&[
            e(
                "Observations/Thoughts",
                "",
                "A Month Of Rust",
                "https://t.com/a",
            ),
            e("Foundation", "", "Rust, PQC, and You", "https://rf.org/pqc"),
            e(
                "Observations/Thoughts",
                "[video] [series]",
                "Part [9] of it",
                "https://y.com/w?v=1",
            ),
            e("News & Blog Posts", "", "Legacy", "https://l.com/"),
        ]);
        assert_eq!(
            md,
            "### Foundation\n\
             * [Rust, PQC, and You](https://rf.org/pqc)\n\
             \n\
             ### Observations/Thoughts\n\
             * [A Month Of Rust](https://t.com/a)\n\
             * [video] [series] [Part \\[9\\] of it](https://y.com/w?v=1)\n\
             \n\
             ### News & Blog Posts\n\
             * [Legacy](https://l.com/)\n"
        );
        assert_eq!(render(&[]), "");
    }

    #[test]
    fn round_trips_through_the_parser() {
        let e = |category, tags, title, url| Entry {
            category,
            tags,
            title,
            url,
        };
        let entries = [
            e("Official", "", "Plain", "https://a.dev/x"),
            e(
                "Rust Walkthroughs",
                "[video]",
                "Part [9 of it",
                "https://b.dev/a_(b)",
            ),
            e(
                "Rust Walkthroughs",
                "[video] [series]",
                "x] [y",
                "https://c.dev/?q=(1)",
            ),
            e(
                "Research",
                "",
                "Opt-in at the [type] level",
                "https://d.dev/",
            ),
            e("Research", "", r"C:\ and \[", "https://e.dev/"),
            e("News & Blog Posts", "", "Legacy", "https://f.dev/"),
        ];
        let md = format!("## Updates from Rust Community\n{}", render(&entries));
        let got: Vec<_> = crate::twir::parse(&md)
            .items
            .into_iter()
            .map(|i| (i.category, i.tags, i.title, i.url))
            .collect();
        let want: Vec<_> = entries
            .iter()
            .map(|e| {
                (
                    e.category.into(),
                    e.tags.into(),
                    e.title.into(),
                    e.url.into(),
                )
            })
            .collect::<Vec<(String, String, String, String)>>();
        assert_eq!(got, want);
    }
}
