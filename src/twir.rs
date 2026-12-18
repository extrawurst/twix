//! Parses TWIR issue markdown (rust-lang/this-week-in-rust `content/` and `draft/`).

use chrono::NaiveDate;

pub mod export;
pub mod git;
pub mod import;

/// The categories of "Updates from Rust Community", in issue order.
pub const CATEGORIES: &[&str] = &[
    "Official",
    "Foundation",
    "Newsletters",
    "Project/Tooling Updates",
    "Observations/Thoughts",
    "Rust Walkthroughs",
    "Research",
    "Miscellaneous",
];

/// Headings that open the community section; mid-2015 issues called it "From the Blogosphere".
pub const SECTIONS: &[&str] = &["updates from rust community", "from the blogosphere"];

#[derive(Debug, PartialEq)]
pub struct Issue {
    pub number: Option<i32>,
    pub date: Option<NaiveDate>,
    pub items: Vec<Item>,
}

#[derive(Debug, PartialEq)]
pub struct Item {
    pub category: String,
    /// Leading tags as written, e.g. "[video] [series]".
    pub tags: String,
    pub title: String,
    pub url: String,
}

pub fn parse(md: &str) -> Issue {
    let mut number = None;
    let mut date = None;
    for line in md.lines().take_while(|l| !l.trim().is_empty()) {
        if let Some((k, v)) = line.split_once(':') {
            match k.trim() {
                "Number" => number = v.trim().parse().ok(),
                "Date" => date = NaiveDate::parse_from_str(v.trim(), "%Y-%m-%d").ok(),
                _ => {}
            }
        }
    }

    let mut items = Vec::new();
    // Heading level of "Updates from Rust Community" once we are inside it.
    let mut section_level = None;
    let mut category = String::from("Miscellaneous");
    let mut in_comment = false;

    for line in md.lines() {
        let trimmed = line.trim();
        // The template's comment contains example items; skip anything commented out.
        if in_comment {
            in_comment = !trimmed.contains("-->");
            continue;
        }
        if trimmed.starts_with("<!--") {
            in_comment = !trimmed.contains("-->");
            continue;
        }

        if let Some((level, text)) = heading(trimmed) {
            let lower = text.to_lowercase();
            // Some issues lack the section heading or put a category at its level.
            let is_category = CATEGORIES.contains(&text);
            match section_level {
                None if SECTIONS.iter().any(|s| lower.contains(s)) => {
                    section_level = Some(level);
                    category = "Miscellaneous".into();
                }
                None if is_category => {
                    section_level = Some(level - 1);
                    category = text.to_string();
                }
                Some(l) if level <= l && !is_category => section_level = None,
                Some(_) => category = text.to_string(),
                None => {}
            }
            continue;
        }

        if section_level.is_some()
            && let Some((tags, title, url)) = list_item(trimmed)
        {
            items.push(Item {
                category: category.clone(),
                tags,
                title,
                url,
            });
        }
    }

    Issue {
        number,
        date,
        items,
    }
}

/// A line of an issue as `parse` sees it; headings and links inside comments don't count.
#[derive(Clone, Copy, PartialEq)]
enum Line<'a> {
    Comment,
    Heading(usize, &'a str),
    Text,
}

fn classify<'a>(lines: &[&'a str]) -> Vec<Line<'a>> {
    let mut in_comment = false;
    lines
        .iter()
        .map(|line| {
            let trimmed = line.trim();
            if in_comment || trimmed.starts_with("<!--") {
                in_comment = !trimmed.contains("-->");
                Line::Comment
            } else if let Some((level, text)) = heading(trimmed) {
                Line::Heading(level, text)
            } else {
                Line::Text
            }
        })
        .collect()
}

/// Where the community section sits, as indexes into the file's lines.
#[derive(Debug, PartialEq)]
pub struct Section {
    pub heading: usize,
    pub level: usize,
    /// Its first sub-heading or link; what comes before is the contributors' how-to comment.
    pub body: usize,
    /// The next section's heading, or the end of the file.
    pub end: usize,
}

/// The section under one of `SECTIONS`' headings; None when the issue has no such heading.
pub fn community_section(lines: &[&str]) -> Option<Section> {
    let kinds = classify(lines);
    let (heading, level) = kinds.iter().enumerate().find_map(|(i, k)| match k {
        Line::Heading(level, text) if SECTIONS.iter().any(|s| text.to_lowercase().contains(s)) => {
            Some((i, *level))
        }
        _ => None,
    })?;
    // As in `parse`: a category at the section's level still belongs to it.
    let end = (heading + 1..lines.len())
        .find(
            |&i| matches!(kinds[i], Line::Heading(l, t) if l <= level && !CATEGORIES.contains(&t)),
        )
        .unwrap_or(lines.len());
    let body = (heading + 1..end)
        .find(|&i| match kinds[i] {
            Line::Heading(..) => true,
            Line::Text => list_item(lines[i].trim()).is_some(),
            Line::Comment => false,
        })
        .unwrap_or(end);
    Some(Section {
        heading,
        level,
        body,
        end,
    })
}

fn lines(md: &str) -> Vec<&str> {
    md.split_inclusive('\n').collect()
}

fn push_line(out: &mut String, line: &str) {
    out.push_str(line);
    if !line.ends_with('\n') {
        out.push('\n');
    }
}

/// `md` with the community section's links set to `links` (category, line), in that order.
/// Headings, comments and blank lines stay as they are, so the diff only shows link changes;
/// a missing category gets its heading in `CATEGORIES` order.
pub fn set_links(md: &str, links: &[(&str, String)]) -> Option<String> {
    let all = lines(md);
    let s = community_section(&all)?;
    let kinds = classify(&all);
    let is_link = |i: usize| {
        (s.heading + 1..s.end).contains(&i)
            && kinds[i] == Line::Text
            && list_item(all[i].trim()).is_some()
    };
    let mut out: String = all
        .iter()
        .enumerate()
        .filter(|&(i, _)| !is_link(i))
        .map(|(_, l)| *l)
        .collect();
    for (category, line) in links {
        out = insert_link(&out, category, line)?;
    }
    Some(out)
}

/// `md` with `line` added at the end of `category`'s sub-heading in the community section,
/// creating the sub-heading in `CATEGORIES` order when it's missing. Nothing else moves.
pub fn insert_link(md: &str, category: &str, line: &str) -> Option<String> {
    let lines = lines(md);
    let s = community_section(&lines)?;
    let kinds = classify(&lines);
    let is_heading =
        |i: usize, f: &dyn Fn(&str) -> bool| matches!(kinds[i], Line::Heading(_, t) if f(t));
    let sub =
        (s.heading + 1..s.end).find(|&i| is_heading(i, &|t| t.eq_ignore_ascii_case(category)));
    let hashes = "#".repeat(s.level + 1);
    let (at, insert) = match sub {
        Some(h) => {
            let sub_end = (h + 1..s.end)
                .find(|&i| matches!(kinds[i], Line::Heading(..)))
                .unwrap_or(s.end);
            let at = (h + 1..sub_end)
                .rev()
                .find(|&i| kinds[i] == Line::Text && list_item(lines[i].trim()).is_some())
                .map_or(h + 1, |i| i + 1);
            (at, format!("{line}\n"))
        }
        None => {
            let later = CATEGORIES
                .iter()
                .position(|c| *c == category)
                .map_or(&[][..], |p| &CATEGORIES[p + 1..]);
            let next = (s.heading + 1..s.end)
                .find(|&i| is_heading(i, &|t| later.iter().any(|c| c.eq_ignore_ascii_case(t))));
            match next {
                Some(i) => (i, format!("{hashes} {category}\n{line}\n\n")),
                None => {
                    let at = (s.heading + 1..s.end)
                        .rev()
                        .find(|&i| !lines[i].trim().is_empty())
                        .map_or(s.heading + 1, |i| i + 1);
                    (at, format!("\n{hashes} {category}\n{line}\n"))
                }
            }
        }
    };
    let mut out = String::new();
    for (i, l) in lines.iter().enumerate() {
        if i == at {
            out.push_str(&insert);
        }
        if i + 1 == lines.len() && at == lines.len() {
            push_line(&mut out, l);
        } else {
            out.push_str(l);
        }
    }
    if at == lines.len() {
        out.push_str(&insert);
    }
    Some(out)
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let level = line.chars().take_while(|&c| c == '#').count();
    (level > 0 && line[level..].starts_with(' ')).then(|| (level, line[level..].trim()))
}

/// A `* ` or `- ` list entry holding a link: tags, title and url.
pub fn list_item(line: &str) -> Option<(String, String, String)> {
    let rest = line
        .strip_prefix("* ")
        .or_else(|| line.strip_prefix("- "))?;
    item_line(rest)
}

/// The repo's spelling of a known category; links right under the section heading have none.
pub fn category(section: &str) -> String {
    if let Some(c) = CATEGORIES.iter().find(|c| c.eq_ignore_ascii_case(section)) {
        return c.to_string();
    }
    if SECTIONS.contains(&section.to_lowercase().as_str()) {
        return "Miscellaneous".into();
    }
    section.to_string()
}

/// Longer lines are spam, not links; they'd bloat the database.
const MAX_LINE: usize = 2000;

/// Splits `[video] [Title](url) trailing text` into tags, title and url.
fn item_line(s: &str) -> Option<(String, String, String)> {
    // Postgres rejects NUL in text: one hostile line would fail every later write.
    if s.len() > MAX_LINE || s.contains('\0') {
        return None;
    }
    let mut rest = s.trim_start();
    let mut tags = Vec::new();
    // A tag is a bracketed word not followed by `(`, i.e. not the link itself.
    while let Some(inner) = rest.strip_prefix('[') {
        let close = matching(inner, '[', ']')?;
        if inner[close + 1..].starts_with('(') {
            break;
        }
        tags.push(&rest[..close + 2]);
        rest = inner[close + 1..].trim_start();
    }

    let start = rest.find('[')?;
    let inner = &rest[start + 1..];
    let close = matching(inner, '[', ']')?;
    let after = inner[close + 1..].strip_prefix('(')?;
    let end = matching(after, '(', ')')?;
    let url = after[..end].trim();
    let title = inner[..close].trim();
    if title.is_empty() || !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    Some((tags.join(" "), unescape(title), url.to_string()))
}

/// Undoes `export::escape`.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('\\', Some(&n @ ('\\' | '[' | ']'))) => {
                out.push(n);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

/// Index of the bracket closing an already-opened one, allowing nesting and backslash escapes.
fn matching(s: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    let mut escaped = false;
    for (i, c) in s.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == open {
            depth += 1;
        } else if c == close {
            if depth == 0 {
                return Some(i);
            }
            depth -= 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_sections_to_categories() {
        assert_eq!(category("rust walkthroughs"), "Rust Walkthroughs");
        assert_eq!(category("Updates from Rust Community"), "Miscellaneous");
        assert_eq!(category("News & Blog Posts"), "News & Blog Posts");
    }

    const CURRENT: &str = "\
Title: This Week in Rust 681
Number: 681
Date: 2026-12-09
Category: This Week in Rust

Hello and welcome.

## Updates from Rust Community

<!--
Each submitted link should be of the form:

* [Title of the linked Page](https://example.com/my_article)
-->

### Foundation
* [Rust, Post-Quantum Cryptography, and You](https://rustfoundation.org/media/pqc/)

### Observations/Thoughts
* [video] [What's next for Rust's type system - lcnr | EuroRust 2026](https://www.youtube.com/watch?v=KwaHjopoDzo)
* [video] [series] [Build a Wallet API in Rust — Part 9](https://www.youtube.com/watch?v=_rgANGT5mQI)

<!-- IMPORTANT NOTE: no longer accepting PRs
See here -->

### Rust Walkthroughs
* [Opt-in at the [type] level](https://example.org/a_(b))

## Crate of the Week
* [not an update](https://crates.io/crates/foo)
";

    #[test]
    fn parses_current_format() {
        let issue = parse(CURRENT);
        assert_eq!(issue.number, Some(681));
        assert_eq!(issue.date, NaiveDate::from_ymd_opt(2026, 12, 9));
        assert_eq!(
            issue.items,
            vec![
                Item {
                    category: "Foundation".into(),
                    tags: String::new(),
                    title: "Rust, Post-Quantum Cryptography, and You".into(),
                    url: "https://rustfoundation.org/media/pqc/".into(),
                },
                Item {
                    category: "Observations/Thoughts".into(),
                    tags: "[video]".into(),
                    title: "What's next for Rust's type system - lcnr | EuroRust 2026".into(),
                    url: "https://www.youtube.com/watch?v=KwaHjopoDzo".into(),
                },
                Item {
                    category: "Observations/Thoughts".into(),
                    tags: "[video] [series]".into(),
                    title: "Build a Wallet API in Rust — Part 9".into(),
                    url: "https://www.youtube.com/watch?v=_rgANGT5mQI".into(),
                },
                Item {
                    category: "Rust Walkthroughs".into(),
                    tags: String::new(),
                    title: "Opt-in at the [type] level".into(),
                    url: "https://example.org/a_(b)".into(),
                },
            ]
        );
    }

    #[test]
    fn sets_links_but_keeps_headings_and_comments() {
        let md = "## Updates from Rust Community\n\n<!--\n* [Example](https://example.com/)\n-->\n\n\
                  ### Official\n\n### Foundation\n* [Old](https://old.dev/)\n\n\
                  ### Project/Tooling Updates\n\n<!-- note -->\n\n### Research\n\n\
                  ## Crate of the Week\n* [crate](https://c.dev/)\n";
        let links = [
            ("Foundation", "* [Kept](https://kept.dev/)".to_string()),
            ("Research", "* [New](https://new.dev/)".to_string()),
            ("Research", "* [Newer](https://newer.dev/)".to_string()),
        ];
        assert_eq!(
            set_links(md, &links).unwrap(),
            "## Updates from Rust Community\n\n<!--\n* [Example](https://example.com/)\n-->\n\n\
             ### Official\n\n### Foundation\n* [Kept](https://kept.dev/)\n\n\
             ### Project/Tooling Updates\n\n<!-- note -->\n\n\
             ### Research\n* [New](https://new.dev/)\n* [Newer](https://newer.dev/)\n\n\
             ## Crate of the Week\n* [crate](https://c.dev/)\n"
        );
        // Unchanged links leave the file byte for byte as it was.
        let same = [("Foundation", "* [Old](https://old.dev/)".to_string())];
        assert_eq!(set_links(md, &same).unwrap(), md);
        assert_eq!(set_links("## Crate of the Week\n", &[]), None);
    }

    #[test]
    fn inserts_links_at_the_end_of_their_category() {
        let md = "## Updates from Rust Community\n### Official\n* [A](https://a.dev/)\n\n\
                  ### Research\n\n## Crate of the Week\n";
        // Missing category: created before the next one in issue order.
        let added = insert_link(md, "Foundation", "* [B](https://b.dev/)").unwrap();
        assert_eq!(
            added,
            "## Updates from Rust Community\n### Official\n* [A](https://a.dev/)\n\n\
             ### Foundation\n* [B](https://b.dev/)\n\n### Research\n\n## Crate of the Week\n"
        );
        let added = insert_link(md, "Official", "* [C](https://c.dev/)").unwrap();
        assert!(added.contains("* [A](https://a.dev/)\n* [C](https://c.dev/)\n\n### Research"));
        let added = insert_link(md, "Research", "* [D](https://d.dev/)").unwrap();
        assert!(added.contains("### Research\n* [D](https://d.dev/)\n\n## Crate"));
    }

    #[test]
    fn rejects_unstorable_lines() {
        assert!(list_item("* [ok](https://a.dev/)").is_some());
        assert_eq!(list_item("* [a\0b](https://a.dev/)"), None);
        assert_eq!(list_item("* [x\0] [a](https://a.dev/)"), None);
        let long = format!("* [{}](https://a.dev/)", "a".repeat(MAX_LINE));
        assert_eq!(list_item(&long), None);
    }

    #[test]
    fn parses_format_quirks() {
        // 2023-03-15: no section heading. 2023-10-25: a category at section level.
        let missing =
            "### Official\n* [Rust 1.68](https://blog.rust-lang.org/x)\n## Crate of the Week\n";
        let same_level = "## Updates from Rust Community\n## Project/Tooling Updates\n* [Strobe](https://a.dev/s)\n### Observations/Thoughts\n* [Search](https://b.dev/s)\n## Crate of the Week\n* [no](https://c.dev)\n";
        let blogosphere = "# From the Blogosphere\n* [Things](https://graydon2.dreamwidth.org/1.html). Text.\n# Other\n";
        let cats = |md| {
            parse(md)
                .items
                .into_iter()
                .map(|i| i.category)
                .collect::<Vec<_>>()
        };
        assert_eq!(cats(missing), vec!["Official"]);
        assert_eq!(
            cats(same_level),
            vec!["Project/Tooling Updates", "Observations/Thoughts"]
        );
        assert_eq!(cats(blogosphere), vec!["Miscellaneous"]);
    }

    #[test]
    fn parses_legacy_format() {
        let md = "\
Title: This Week in Rust 112
Number: 112
Date: 2016-01-04

# Updates from Rust Community
## News & Blog Posts
* [Async IO in Rust (part III)](https://medium.com/@paulcolomiets/async-io).
* [Writing an OS in Rust](http://os.phil-opp.com/remap.html). Part of the series [OS](http://os.phil-opp.com/).
## Notable New Crates & Project Updates
* [Shiplift](https://github.com/softprops/shiplift). Docker.
# Updates from Rust Core
* [ignored](https://github.com/rust-lang/rust/pull/1)
";
        let issue = parse(md);
        assert_eq!(issue.number, Some(112));
        let got: Vec<_> = issue
            .items
            .iter()
            .map(|i| (i.category.as_str(), i.url.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    "News & Blog Posts",
                    "https://medium.com/@paulcolomiets/async-io"
                ),
                ("News & Blog Posts", "http://os.phil-opp.com/remap.html"),
                (
                    "Notable New Crates & Project Updates",
                    "https://github.com/softprops/shiplift"
                ),
            ]
        );
    }
}
