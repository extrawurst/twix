use super::{ago, list::back_to};
use chrono::TimeDelta;

#[test]
fn back_to_stays_on_site() {
    let to = |back| {
        let r = back_to(back, "item-1");
        r.headers()["location"].to_str().unwrap().to_owned()
    };
    assert_eq!(
        to(Some("/community?f=unrated")),
        "/community?f=unrated#item-1"
    );
    for bad in [
        None,
        Some("https://evil.example"),
        Some("//evil.example"),
        Some("/\\evil"),
        Some("/a\nb"),
    ] {
        assert_eq!(to(bad), "/community#item-1", "{bad:?}");
    }
}

#[test]
fn ago_picks_the_largest_whole_unit() {
    for (secs, want) in [
        (0, "seconds ago"),
        (59, "seconds ago"),
        (60, "1 min ago"),
        (3599, "59 min ago"),
        (3600, "1 hour ago"),
        (2 * 3600, "2 hours ago"),
        (86399, "23 hours ago"),
        (86400, "1 day ago"),
        (3 * 86400, "3 days ago"),
    ] {
        assert_eq!(ago(TimeDelta::seconds(secs)), want, "{secs}s");
    }
}
