//! The static "How it works" page.

use askama::Template;
use axum::response::Response;

use crate::{auth::SignedIn, db, page};

#[derive(Template)]
#[template(path = "guide.html")]
struct GuidePage {
    me: db::User,
}

pub async fn show(SignedIn(me): SignedIn) -> Response {
    page(GuidePage { me })
}

#[cfg(test)]
mod tests {
    /// A new table means the guide's data model needs an update.
    #[test]
    fn guide_covers_every_table() {
        let guide = include_str!("../../templates/guide.html");
        for line in include_str!("../schema.rs").lines() {
            if let Some((table, _)) = line.strip_prefix("    ").and_then(|l| l.split_once(" (")) {
                assert!(
                    guide.contains(table),
                    "templates/guide.html doesn't mention table `{table}`"
                );
            }
        }
    }
}
