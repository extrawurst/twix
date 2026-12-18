//! URL cleanup, the duplicate-detection key, and reading a page's title (fetching is fetch.rs).

use std::cmp::Reverse;

pub mod fetch;
pub mod suggest;

use url::Url;

/// Query params that only track the click and never change the page.
const TRACKING: &[&str] = &[
    "fbclid", "gclid", "mc_cid", "mc_eid", "ref_src", "igshid", "si",
];

#[derive(Debug, Clone)]
pub struct Link {
    /// Tracking-free URL, as it should appear in the issue.
    pub url: String,
    /// Normalized form for duplicate detection.
    pub key: String,
    pub domain: String,
    /// GitHub account the URL belongs to, if it is evident from the URL.
    pub author_guess: Option<String>,
}

pub fn parse(raw: &str) -> Option<Link> {
    let mut url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    // `Url` already lowercases the host.
    let domain = url.host_str()?.trim_start_matches("www.").to_string();
    let host = domain.trim_start_matches("m.");
    // YouTube adds share noise like `feature=youtu.be`; only these params select content.
    let youtube = host == "youtube.com" || host.ends_with(".youtube.com");
    let youtube_watch = youtube && url.path() == "/watch";
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !is_tracking(k))
        .filter(|(k, _)| !youtube_watch || matches!(k.as_ref(), "v" | "t" | "list"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(&kept);
    }

    Some(Link {
        key: key(&url, host, kept),
        author_guess: author_guess(&url, &domain),
        url: url.to_string(),
        domain,
    })
}

fn is_tracking(k: &str) -> bool {
    k.starts_with("utm_") || TRACKING.contains(&k)
}

/// Scheme, `www.`/`m.`, trailing slashes, `index.html` and param order don't count; nor does
/// the fragment, unless it is what identifies the page (see `significant_fragment`).
fn key(url: &Url, host: &str, mut query: Vec<(String, String)>) -> String {
    let mut path = url.path().trim_end_matches('/');
    for suffix in ["/index.html", "/index.htm"] {
        path = path.strip_suffix(suffix).unwrap_or(path);
    }
    // youtu.be/ID and youtube.com/watch?v=ID&t=.. are the same video.
    let base = if host == "youtu.be" {
        format!("youtube.com/watch?v={}", path.trim_start_matches('/'))
    } else {
        if host == "youtube.com" && path == "/watch" {
            query.retain(|(k, _)| k == "v");
        }
        query.sort();
        let query: Vec<String> = query.iter().map(|(k, v)| format!("{k}={v}")).collect();
        if query.is_empty() {
            format!("{host}{path}")
        } else {
            format!("{host}{path}?{}", query.join("&"))
        }
    };
    match significant_fragment(url) {
        Some(f) => format!("{base}#{f}"),
        None => base,
    }
}

/// Kept for SPA routes (`#/news`, `#!/topic`) and on site roots (`netstack.fm/#episode-5`), where the
/// fragment selects the content; dropped for in-page anchors and tracking (`#start`, `#.Xy7-reddit`).
fn significant_fragment(url: &Url) -> Option<&str> {
    let f = url.fragment().filter(|f| !f.is_empty())?;
    let root = url.path().trim_end_matches('/').is_empty() && url.query().is_none();
    (f.starts_with('/') || f.starts_with('!') || (root && !f.starts_with('.'))).then_some(f)
}

fn author_guess(url: &Url, domain: &str) -> Option<String> {
    let first_segment = || {
        url.path_segments()?
            .find(|s| !s.is_empty())
            .map(str::to_lowercase)
    };
    match domain {
        "github.com" | "gist.github.com" => first_segment(),
        d => d
            .strip_suffix(".github.io")
            .filter(|u| !u.contains('.'))
            .map(str::to_string),
    }
}

/// Content of `<meta property="{name}" content="…">`, in either attribute order.
fn meta<'a>(html: &'a str, name: &str) -> Option<&'a str> {
    let i = html.find(&format!("\"{name}\""))?;
    let tag = &html[html[..i].rfind('<')?..html[i..].find('>')? + i];
    let start = tag.find("content=")? + "content=".len();
    let quote = tag[start..].chars().next()?;
    let value = &tag[start + quote.len_utf8()..];
    Some(&value[..value.find(quote)?])
}

/// Decodes first, so `&nbsp;` collapses like any other space.
fn clean(raw: &str) -> String {
    decode_entities(raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The page title as the post's own headline confirms it, else minus the site name.
pub(crate) fn title(html: &str, domain: &str) -> Option<String> {
    // ASCII lowercasing keeps byte offsets valid for slicing `html`.
    let lower = html.to_ascii_lowercase();
    let plain = || {
        let open = lower.find("<title")?;
        let start = lower[open..].find('>')? + open + 1;
        let end = lower[start..].find("</title>")? + start;
        Some(&html[start..end])
    };
    let full = clean(meta(html, "og:title").or_else(plain)?);
    // GitHub titles read "GitHub - owner/repo: description".
    let full = full.strip_prefix("GitHub - ").unwrap_or(&full).to_string();
    let mut site = Site::new(meta(html, "og:site_name").map(clean).as_deref(), domain);
    site.author = meta(html, "author")
        .map(|a| squash(&clean(a)))
        .filter(|a| !a.is_empty());
    // The JSON-LD headline is the most reliable, so it goes first. Some blogs have no <h1>
    // and put the post title in the first <h2>.
    let text = headline(html)
        .and_then(|h| confirmed(&full, &[h], &site))
        .or_else(|| confirmed(&full, &headings(html, &lower, "h1"), &site))
        .or_else(|| confirmed(&full, &headings(html, &lower, "h2"), &site))
        .unwrap_or_else(|| strip_site(&full, &site));
    (!text.is_empty()).then_some(text)
}

/// JSON-LD `"headline"`, which blogs and CMSs emit for search engines.
fn headline(html: &str) -> Option<String> {
    let i = html.find("\"headline\"")? + "\"headline\"".len();
    let rest = html[i..].trim_start().strip_prefix(':')?;
    let value: String = serde_json::Deserializer::from_str(rest)
        .into_iter()
        .next()?
        .ok()?;
    Some(clean(&value)).filter(|v| !v.is_empty())
}

/// Text of the first few `<h1>`s (or `<h2>`s); one may be the site's logo, so all are candidates.
fn headings(html: &str, lower: &str, tag: &str) -> Vec<String> {
    let (open_tag, close_tag) = (format!("<{tag}"), format!("</{tag}>"));
    let mut found = Vec::new();
    let mut from = 0;
    while found.len() < 5
        && let Some(open) = lower[from..].find(&open_tag).map(|i| i + from)
    {
        let Some(start) = lower[open..].find('>').map(|i| i + open + 1) else {
            break;
        };
        let Some(end) = lower[start..].find(&close_tag).map(|i| i + start) else {
            break;
        };
        let mut text = String::new();
        let mut in_tag = false;
        for c in html[start..end].chars() {
            match c {
                '<' => in_tag = true,
                '>' => in_tag = false,
                c if !in_tag => text.push(c),
                _ => {}
            }
        }
        let text = clean(&text);
        if !text.is_empty() {
            found.push(text);
        }
        from = end;
    }
    found
}

const SEPARATORS: &[&str] = &[" | ", " - ", " — ", " – ", " · ", " :: ", " » "];

fn squash(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_lowercase()
}

/// Recognizes title segments that name the site rather than the post.
struct Site {
    /// The domain's name: "zed.dev" → "zed", "blog.rust-lang.org" → "rustlang".
    name: String,
    declared: Option<String>,
    /// `<meta name="author">`, matched whole: "Interview with Jane Doe" mustn't count.
    author: Option<String>,
}

impl Site {
    fn new(declared: Option<&str>, domain: &str) -> Self {
        let labels: Vec<&str> = domain.split('.').collect();
        Self {
            name: squash(
                labels
                    .get(labels.len().saturating_sub(2))
                    .copied()
                    .unwrap_or(domain),
            ),
            declared: declared.map(squash).filter(|s| !s.is_empty()),
            author: None,
        }
    }

    fn names(&self, segment: &str) -> bool {
        let seg = squash(segment);
        !seg.is_empty()
            && (self
                .declared
                .as_ref()
                .is_some_and(|s| seg.contains(s.as_str()) || s.contains(&seg))
                || self.author.as_ref() == Some(&seg)
                || (self.name.len() >= 3 && seg.contains(&self.name)))
    }
}

/// The part of `title` that a headline/`<h1>` candidate confirms as the post title:
/// "FOO's blog | Post title" with `<h1>Post title</h1>` → "Post title". Among several
/// matches (one `<h1>` may be the blog's logo) the longest wins: post titles tend to be
/// longer than blog names.
fn confirmed(title: &str, candidates: &[String], site: &Site) -> Option<String> {
    let segments: Vec<&str> = SEPARATORS.iter().fold(vec![title], |parts, sep| {
        parts
            .iter()
            .flat_map(|p| p.split(sep))
            .map(str::trim)
            .collect()
    });
    let matched = |c: &String| -> Option<String> {
        let cq = squash(c);
        if cq.len() < 3 || site.names(c) {
            return None;
        }
        if squash(title) == cq {
            return Some(title.to_string());
        }
        if let Some(seg) = segments.iter().find(|s| squash(s) == cq) {
            return Some(seg.to_string());
        }
        // Headlines spanning a separator ("Part 1 - Parsing"); long enough not to be a fluke.
        let i = title
            .find(c.as_str())
            .filter(|_| c.split_whitespace().count() >= 3)?;
        Some(title[i..i + c.len()].to_string())
    };
    // `min_by_key` keeps the first of equally long matches.
    candidates
        .iter()
        .filter_map(matched)
        .min_by_key(|m| Reverse(m.len()))
}

/// Fallback: drop a leading or trailing segment that names the site.
fn strip_site(title: &str, site: &Site) -> String {
    let mut t = title.trim();
    if let Some((sep, i)) = SEPARATORS
        .iter()
        .filter_map(|s| t.rfind(s).map(|i| (s, i)))
        .max_by_key(|(_, i)| *i)
        && site.names(&t[i + sep.len()..])
        && !t[..i].trim().is_empty()
    {
        t = t[..i].trim();
    }
    if let Some((sep, i)) = SEPARATORS
        .iter()
        .filter_map(|s| t.find(s).map(|i| (s, i)))
        .min_by_key(|(_, i)| *i)
        && site.names(&t[..i])
        && !t[i + sep.len()..].trim().is_empty()
    {
        t = t[i + sep.len()..].trim();
    }
    t.to_string()
}

/// `&amp;` goes last, so `&amp;lt;` stays `&lt;`.
fn decode_entities(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_of(u: &str) -> String {
        parse(u).unwrap().key
    }

    #[test]
    fn strips_tracking_params() {
        let l = parse("https://blog.example.com/post?utm_source=x&id=3&fbclid=abc#top").unwrap();
        assert_eq!(l.url, "https://blog.example.com/post?id=3#top");
        assert_eq!(l.key, "blog.example.com/post?id=3");
    }

    #[test]
    fn equivalent_urls_share_a_key() {
        let k = key_of("https://example.com/post/");
        assert_eq!(key_of("http://www.example.com/post"), k);
        assert_eq!(key_of("https://example.com/post/index.html"), k);
        assert_eq!(key_of("https://example.com/post?utm_campaign=rss"), k);
        assert_ne!(key_of("https://example.com/post2"), k);
    }

    #[test]
    fn fragments_count_only_when_they_identify_the_page() {
        assert_ne!(
            key_of("https://netstack.fm/#episode-5"),
            key_of("https://netstack.fm/#episode-7")
        );
        assert_ne!(
            key_of("https://dotenv-linter.github.io/#/whats_new/v310"),
            key_of("https://dotenv-linter.github.io/#/whats_new/v300")
        );
        assert_eq!(
            key_of("https://rustnigeria.curated.co/issues/1#start"),
            key_of("https://rustnigeria.curated.co/issues/1")
        );
        assert_eq!(
            key_of("https://blog.example.com/post.html#.Xy7c6ukK2fc.reddit"),
            key_of("https://blog.example.com/post.html")
        );
    }

    #[test]
    fn youtube_variants_share_a_key() {
        let k = key_of("https://www.youtube.com/watch?v=KwaHjopoDzo");
        assert_eq!(key_of("https://youtu.be/KwaHjopoDzo"), k);
        assert_eq!(key_of("https://m.youtube.com/watch?t=42&v=KwaHjopoDzo"), k);
        assert_eq!(key_of("https://youtu.be/KwaHjopoDzo?si=tracking"), k);
        assert_eq!(
            parse("https://www.youtube.com/watch?v=KwaHjopoDzo&feature=youtu.be&t=42")
                .unwrap()
                .url,
            "https://www.youtube.com/watch?v=KwaHjopoDzo&t=42"
        );
        // Only YouTube itself, not every host ending in "youtube.com".
        assert_eq!(
            parse("https://notyoutube.com/watch?v=1&feature=x")
                .unwrap()
                .url,
            "https://notyoutube.com/watch?v=1&feature=x"
        );
    }

    #[test]
    fn guesses_github_authors() {
        let guess = |u: &str| parse(u).unwrap().author_guess;
        assert_eq!(
            guess("https://github.com/Softprops/shiplift"),
            Some("softprops".into())
        );
        assert_eq!(
            guess("https://xd009642.github.io/2026/12/07/x/"),
            Some("xd009642".into())
        );
        assert_eq!(
            guess("https://gist.github.com/someone/abc"),
            Some("someone".into())
        );
        assert_eq!(guess("https://blog.example.com/x"), None);
    }

    #[test]
    fn rejects_non_http() {
        assert!(parse("ftp://example.com/x").is_none());
        assert!(parse("not a url").is_none());
    }

    #[test]
    fn strips_site_names() {
        let strip = |t, site, d| strip_site(t, &Site::new(site, d));
        assert_eq!(
            strip("GPUI Has Its Own Repository - Zed Blog", None, "zed.dev"),
            "GPUI Has Its Own Repository"
        );
        assert_eq!(
            strip(
                "This Month in Rust OSDev: November 2026 | Rust OSDev",
                None,
                "rust-osdev.com"
            ),
            "This Month in Rust OSDev: November 2026"
        );
        assert_eq!(
            strip(
                "Rewriting the Renderer in Rust (2026) - Shopify",
                None,
                "shopify.engineering"
            ),
            "Rewriting the Renderer in Rust (2026)"
        );
        assert_eq!(
            strip(
                "The Rust Blog · Announcing Rust 1.90",
                Some("Rust Blog"),
                "blog.rust-lang.org"
            ),
            "Announcing Rust 1.90"
        );
        // Separators that are part of the title stay.
        assert_eq!(
            strip(
                "What's next for Rust's type system - lcnr | EuroRust 2026",
                Some("YouTube"),
                "youtube.com"
            ),
            "What's next for Rust's type system - lcnr | EuroRust 2026"
        );
        // Never strips down to nothing.
        assert_eq!(strip("Zed Blog", None, "zed.dev"), "Zed Blog");
    }

    #[test]
    fn prefers_the_confirmed_post_title() {
        let page = |title: &str, body: &str| {
            format!("<html><head><title>{title}</title></head><body>{body}</body>")
        };
        // Blog name unrelated to the domain, in front.
        let html = page(
            "Foo's Ramblings | Why traits are great",
            "<h1><a href=/>Foo's Ramblings</a></h1><article><h1>Why traits are great</h1>",
        );
        assert_eq!(
            title(&html, "bar.io").as_deref(),
            Some("Why traits are great")
        );
        // The logo h1 names the site and is skipped.
        let html = page(
            "GPUI Has Its Own Repository - Zed Blog",
            "<h1>Zed Blog</h1><h1>GPUI Has Its <em>Own</em> Repository</h1>",
        );
        assert_eq!(
            title(&html, "zed.dev").as_deref(),
            Some("GPUI Has Its Own Repository")
        );
        // No <h1>: the post title is the first <h2> (blog.rust-lang.org/inside-rust).
        let html = page(
            "Leadership Council update (December 2026) | Inside Rust Blog",
            "<h2>Leadership Council update (December 2026)</h2><h2>Meeting minutes</h2>",
        );
        assert_eq!(
            title(&html, "blog.rust-lang.org").as_deref(),
            Some("Leadership Council update (December 2026)")
        );
        // A script-rendered page with only the author's name to go on.
        let html = r#"<head><meta name="author" content="Renz Frederick P. Bañas" />
            <title>Should you join the Rustaceans? — Renz Frederick P. Bañas</title></head>"#;
        assert_eq!(
            title(html, "d3nzus.github.io").as_deref(),
            Some("Should you join the Rustaceans?")
        );
        // The author must be the whole segment, not just mentioned in it.
        let html = r#"<head><meta name="author" content="Jane Doe" />
            <title>Interview with Jane Doe | Notes</title></head>"#;
        assert_eq!(
            title(html, "x.org").as_deref(),
            Some("Interview with Jane Doe | Notes")
        );
        // A headline spanning a separator.
        let html = page("Part 1 - Parsing | Notes", "<h1>Part 1 - Parsing</h1>");
        assert_eq!(title(&html, "x.org").as_deref(), Some("Part 1 - Parsing"));
        // JSON-LD headline, with escapes.
        let html = page(
            "Don’t \"panic\" &amp; more | Blog of Q",
            r#"<script type="application/ld+json">{"@type":"BlogPosting","headline":"Don\u2019t \"panic\" & more"}</script>"#,
        );
        assert_eq!(
            title(&html, "q.example").as_deref(),
            Some("Don’t \"panic\" & more")
        );
        // Nothing confirms: fall back to the site-name rule.
        let html = page("Rewriting it - Shopify", "<p>no headings</p>");
        assert_eq!(
            title(&html, "shopify.engineering").as_deref(),
            Some("Rewriting it")
        );
    }

    #[test]
    fn non_ascii_case_changes_dont_panic() {
        // The Kelvin sign lowercases to a shorter "k", which used to shift byte offsets.
        let html = "\u{212A}\u{212A}\u{212A}<title>Kelvin</title><h1>Kelvin</h1>";
        assert_eq!(title(html, "example.com").as_deref(), Some("Kelvin"));
    }

    #[test]
    fn extracts_titles() {
        let html = r#"<html><head><title>Post | Blog</title>
            <meta property="og:title" content="Don&#39;t chop your bits off"></head>"#;
        assert_eq!(
            title(html, "blog.example.com").as_deref(),
            Some("Don't chop your bits off")
        );
        assert_eq!(
            title(
                r#"<meta property="og:title" content="GitHub - liveask/liveask: Q&amp;A">"#,
                "github.com"
            )
            .as_deref(),
            Some("liveask/liveask: Q&A")
        );
        assert_eq!(
            title("<TITLE>\n  Plain   title </TITLE>", "example.com").as_deref(),
            Some("Plain title")
        );
        assert_eq!(
            title(r#"<meta content="Reversed" property="og:title">"#, "x.org").as_deref(),
            Some("Reversed")
        );
    }

    #[test]
    fn decodes_entities_once() {
        assert_eq!(
            decode_entities("&amp;lt;b&amp;gt; &lt;i&gt;"),
            "&lt;b&gt; <i>"
        );
        assert_eq!(clean(" a&nbsp; b &nbsp;"), "a b");
    }
}
