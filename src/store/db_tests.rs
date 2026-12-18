//! Runs the store's own SQL against a real Postgres, inside a transaction that's always rolled
//! back. Skipped unless TWIX_TEST_DATABASE_URL is set; `just test-db` points it at the local
//! Docker database.

use chrono::TimeZone;
use diesel_async::{AsyncConnection, RunQueryDsl};

use super::*;
use crate::db::Role;
use crate::schema::{items, pr_link_ratings, pr_links, ratings, users};

/// A connection inside a test transaction; None when no test database is configured.
async fn test_conn() -> Option<AsyncPgConnection> {
    let url = crate::db::test_database_url().await?;
    let mut conn = AsyncPgConnection::establish(&url).await.unwrap();
    conn.begin_test_transaction().await.unwrap();
    Some(conn)
}

async fn editor(conn: &mut Conn, login: &str, role: Role) -> i32 {
    diesel::insert_into(users::table)
        .values((users::github_login.eq(login), users::role.eq(role)))
        .returning(users::id)
        .get_result(conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn votes_closes_and_edits_against_postgres() {
    let Some(mut conn) = test_conn().await else {
        return;
    };
    let conn = &mut conn;

    let ed = editor(conn, "zz-editor", Role::Editor).await;
    let reader = editor(conn, "zz-reader", Role::Reader).await;
    let draft = upsert_issue(
        conn,
        "9999-12-31-zz.md",
        Some(99_999),
        chrono::NaiveDate::MAX,
        false,
    )
    .await
    .unwrap();
    assert_eq!(current_draft(conn).await.unwrap().unwrap().id, draft);

    // An open PR proposing one link, voted on by an editor and a reader.
    upsert_pr_links(
        conn,
        &[NewPrLink {
            pr_number: 999_999,
            pr_title: "Add a link".into(),
            pr_author: "someone".into(),
            pr_created_at: chrono::Utc::now(),
            url: "https://zz.example/post".into(),
            url_key: "zz.example/post".into(),
            domain: "zz.example".into(),
            title: "A post".into(),
            category: "Observations/Thoughts".into(),
            tags: String::new(),
            author_github: None,
            draft_file: None,
            commit_oid: None,
        }],
    )
    .await
    .unwrap();
    let link: i32 = pr_links::table
        .filter(pr_links::pr_number.eq(999_999))
        .select(pr_links::id)
        .first(conn)
        .await
        .unwrap();
    toggle_vote(conn, VoteOn::PrLink(link), ed, Verdict::Accepted)
        .await
        .unwrap();
    // Readers can't vote through the app; insert directly to check it's ignored.
    diesel::insert_into(pr_link_ratings::table)
        .values((
            pr_link_ratings::pr_link_id.eq(link),
            pr_link_ratings::editor_id.eq(reader),
            pr_link_ratings::verdict.eq(Verdict::Denied),
        ))
        .execute(conn)
        .await
        .unwrap();
    let open = open_pr_links(conn, ed).await.unwrap();
    let row = open.iter().find(|r| r.id == link).unwrap();
    assert_eq!(row.accepted_by.as_deref(), Some("zz-editor"));
    assert_eq!(row.denied_by, None, "a reader's vote must not count");

    // Voting collapsed it for the voter only; expand and collapse are idempotent.
    let collapsed = |rows: Vec<OpenPrLink>| rows.iter().find(|r| r.id == link).unwrap().collapsed;
    assert!(collapsed(open_pr_links(conn, ed).await.unwrap()));
    assert!(!collapsed(open_pr_links(conn, reader).await.unwrap()));
    for on in [false, false, true, true] {
        set_pr_collapsed(conn, 999_999, ed, on).await.unwrap();
        assert_eq!(collapsed(open_pr_links(conn, ed).await.unwrap()), on);
    }

    // Accepted close: the link joins the draft with the editor's vote, not the reader's.
    assert_eq!(
        add_closed_pr_links(conn, 999_999, ed).await.unwrap(),
        Some(ClosedLinks {
            added: 1,
            elsewhere: 0
        })
    );
    let items = draft_items(conn, draft, ed).await.unwrap();
    let [item] = &items[..] else {
        panic!("{items:?}")
    };
    assert_eq!(item.submitted_by.as_deref(), Some("zz-editor"));
    assert_eq!(item.accepted_by.as_deref(), Some("zz-editor"));
    assert_eq!(item.denied_by, None);
    assert_eq!(item.mine, Some(Verdict::Accepted));
    assert!(item.collapsed, "the PR link's collapse carries over");
    // Twice is a no-op.
    assert_eq!(
        add_closed_pr_links(conn, 999_999, ed).await.unwrap(),
        Some(ClosedLinks {
            added: 0,
            elsewhere: 0
        })
    );

    // Collapsing a draft item changes nothing but the editor's own view; expanding keeps the vote.
    set_item_collapsed(conn, item.id, ed, true).await.unwrap();
    let mine = &draft_items(conn, draft, ed).await.unwrap()[0];
    assert!(mine.collapsed);
    assert_eq!(mine.accepted_by.as_deref(), Some("zz-editor"));
    assert!(!draft_items(conn, draft, reader).await.unwrap()[0].collapsed);
    set_item_collapsed(conn, item.id, ed, false).await.unwrap();
    let mine = &draft_items(conn, draft, ed).await.unwrap()[0];
    assert!(!mine.collapsed);
    assert_eq!(mine.mine, Some(Verdict::Accepted));

    // Voting the same way again clears the vote.
    toggle_vote(conn, VoteOn::Item(item.id), ed, Verdict::Accepted)
        .await
        .unwrap();
    let mine = &draft_items(conn, draft, ed).await.unwrap()[0];
    assert_eq!(mine.mine, None);
    assert!(!mine.collapsed, "clearing a vote doesn't collapse");

    // A new URL drops the votes cast on the old one; the same URL keeps them.
    toggle_vote(conn, VoteOn::Item(item.id), ed, Verdict::Accepted)
        .await
        .unwrap();
    assert!(
        draft_items(conn, draft, ed).await.unwrap()[0].collapsed,
        "a vote collapses"
    );
    let edit = |url: &str, key: &str| ItemEdit {
        url: url.into(),
        url_key: key.into(),
        domain: "zz.example".into(),
        title: "Renamed".into(),
        category: "Observations/Thoughts".into(),
        tags: String::new(),
        author_github: None,
    };
    update_item(
        conn,
        item.id,
        edit("https://zz.example/post", "zz.example/post"),
        ed,
    )
    .await
    .unwrap();
    let votes = ratings::table.filter(ratings::item_id.eq(item.id)).count();
    assert_eq!(votes.get_result::<i64>(conn).await.unwrap(), 1);
    update_item(
        conn,
        item.id,
        edit("https://zz.example/other", "zz.example/other"),
        ed,
    )
    .await
    .unwrap();
    assert_eq!(votes.get_result::<i64>(conn).await.unwrap(), 0);

    // The new CHECKs hold.
    let bad = diesel::update(users::table.find(reader))
        .set(users::deactivated_at.eq(chrono::Utc::now()))
        .execute(conn)
        .await;
    assert!(
        bad.is_err(),
        "deactivated_at without deactivated_by must fail"
    );
}

fn submission(pr: i32, key: &str, oid: &str, day: u32) -> NewPrSubmission {
    NewPrSubmission {
        url_key: key.into(),
        url: format!("https://{key}"),
        title: "A post".into(),
        domain: "zz-sec.example".into(),
        github_login: "contributor".into(),
        pr_number: pr,
        pr_state: PrState::Closed,
        reason: None,
        pr_created_at: chrono::Utc
            .with_ymd_and_hms(2026, 12, day, 0, 0, 0)
            .unwrap(),
        pr_author: "contributor".into(),
        merged_by: None,
        bulk: false,
        commit_oid: Some(oid.into()),
        pr_merged_at: None,
    }
}

fn pr_link(pr: i32, key: &str, oid: &str, day: u32) -> NewPrLink {
    NewPrLink {
        pr_number: pr,
        pr_title: "Links".into(),
        pr_author: format!("author-{pr}"),
        pr_created_at: chrono::Utc
            .with_ymd_and_hms(2026, 12, day, 0, 0, 0)
            .unwrap(),
        url: format!("https://{key}"),
        url_key: key.into(),
        domain: "zz-sec.example".into(),
        title: "A post".into(),
        category: "Research".into(),
        tags: String::new(),
        author_github: None,
        draft_file: None,
        commit_oid: Some(oid.into()),
    }
}

async fn submissions_of(conn: &mut Conn, pr: i32) -> i64 {
    use crate::schema::pr_submissions::dsl as ps;
    ps::pr_submissions
        .filter(ps::pr_number.eq(pr))
        .count()
        .get_result(conn)
        .await
        .unwrap()
}

/// Distinct (login, bulk) of a PR's rows.
async fn rows_of(conn: &mut Conn, pr: i32) -> Vec<(String, bool)> {
    use crate::schema::pr_submissions::dsl as ps;
    ps::pr_submissions
        .filter(ps::pr_number.eq(pr))
        .select((ps::github_login, ps::bulk))
        .distinct()
        .order(ps::github_login)
        .load(conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn section_prs_against_postgres() {
    let Some(mut conn) = test_conn().await else {
        return;
    };
    let conn = &mut conn;
    let ed = editor(conn, "zz-sec-editor", Role::Editor).await;
    let other = editor(conn, "zz-sec-other", Role::Editor).await;
    let draft = upsert_issue(
        conn,
        "9999-12-30-zz-sec.md",
        Some(99_998),
        chrono::NaiveDate::MAX,
        false,
    )
    .await
    .unwrap();
    let item = |key: &str| NewItem {
        issue_id: draft,
        url: format!("https://{key}"),
        url_key: key.into(),
        domain: "zz-sec.example".into(),
        title: key.into(),
        category: "Research".into(),
        tags: String::new(),
        author_github: None,
        submitted_by: None,
        source_key: Some(key.into()),
    };
    let unvoted = insert_item(conn, &item("zz-sec.example/unvoted"))
        .await
        .unwrap();
    let voted = insert_item(conn, &item("zz-sec.example/voted"))
        .await
        .unwrap();
    toggle_vote(conn, VoteOn::Item(voted), other, Verdict::Accepted)
        .await
        .unwrap();

    // Recording approves nothing: the PR history credits the PR's author once it merges.
    let record = |pr, editor_id| NewSectionPr {
        issue_id: draft,
        pr_number: pr,
        branch: "community-updates-99998",
        editor_id,
        head_sha: "abc",
        taken_at: chrono::Utc::now(),
    };
    record_section_pr(conn, &record(999_991, ed)).await.unwrap();
    let rows = draft_items(conn, draft, ed).await.unwrap();
    let by = |id: i32| {
        rows.iter()
            .find(|r| r.id == id)
            .unwrap()
            .accepted_by
            .clone()
    };
    assert_eq!(by(unvoted), None);
    assert_eq!(by(voted).as_deref(), Some("zz-sec-other"));

    // A new section PR locks voting; closed unmerged unlocks it, updating relocks it.
    let locks = async |conn: &mut Conn| {
        section_pr(conn, draft)
            .await
            .unwrap()
            .unwrap()
            .locks_voting()
    };
    assert!(locks(conn).await);
    set_section_pr_state(conn, 999_991, PrState::Closed)
        .await
        .unwrap();
    assert!(!locks(conn).await);
    assert!(
        unmerged_section_prs(conn)
            .await
            .unwrap()
            .contains(&(999_991, PrState::Closed))
    );
    record_section_pr(conn, &record(999_991, ed)).await.unwrap();
    assert!(locks(conn).await);
    set_section_pr_state(conn, 999_991, PrState::Merged)
        .await
        .unwrap();
    assert!(locks(conn).await);
    assert!(
        !unmerged_section_prs(conn)
            .await
            .unwrap()
            .iter()
            .any(|(n, _)| *n == 999_991)
    );
    assert_eq!(
        vote_approvers(conn, &[unvoted, voted]).await.unwrap(),
        [(voted, "zz-sec-other".to_string())].into()
    );

    // The scan of the merged PR, where every row is bulk, and the contributor's own closed PR.
    // The section PR's author approves what nobody voted on; a ✓ wins.
    let merged = |key: &str, login: &str| NewPrSubmission {
        github_login: login.into(),
        pr_state: PrState::Merged,
        pr_author: "zz-sec-editor".into(),
        merged_by: Some("zz-sec-merger".into()),
        bulk: true,
        ..submission(999_991, key, "m1", 4)
    };
    replace_pr_submissions(
        conn,
        Some(&[999_990, 999_991]),
        &[
            NewPrSubmission {
                github_login: "zz-sec-contrib".into(),
                pr_author: "zz-sec-contrib".into(),
                ..submission(999_990, "zz-sec.example/unvoted", "m0", 5)
            },
            merged("zz-sec.example/unvoted", "zz-sec-contrib"),
            merged("zz-sec.example/voted", "zz-sec-editor"),
        ],
    )
    .await
    .unwrap();
    let history = history(conn, HistoryBy::Domain("zz-sec.example"), None, 10)
        .await
        .unwrap();
    let approver = |title: &str| {
        history
            .iter()
            .find(|h| h.title == title)
            .and_then(|h| h.approver.clone())
    };
    assert_eq!(
        approver("zz-sec.example/unvoted").as_deref(),
        Some("zz-sec-editor"),
        "{history:?}"
    );
    assert_eq!(
        approver("zz-sec.example/voted").as_deref(),
        Some("zz-sec-other")
    );
    let submitters = |title: &str| {
        history
            .iter()
            .find(|h| h.title == title)
            .map(|h| h.submitters.clone())
            .unwrap()
    };
    assert_eq!(submitters("zz-sec.example/unvoted"), ["zz-sec-contrib"]);
    assert_eq!(submitters("zz-sec.example/voted"), Vec::<String>::new());
    // Stored rows of a section PR are its author's, so a merged-in contributor isn't an editor.
    assert_eq!(
        rows_of(conn, 999_991).await,
        [("zz-sec-editor".into(), true)]
    );
    let editors: Vec<String> = editor_summaries(conn, EditorSort::Approved)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.login)
        .filter(|l| l.starts_with("zz-sec"))
        .collect();
    assert!(
        editors.contains(&"zz-sec-editor".to_string()),
        "{editors:?}"
    );
    assert!(
        !editors.contains(&"zz-sec-contrib".to_string()),
        "{editors:?}"
    );
    contributor_summaries(conn, Some("zz-sec"), ContributorSort::Approved, 5, 0)
        .await
        .unwrap();

    // Upsert: the same PR keeps its opener; a new PR becomes current, both stay section PRs.
    record_section_pr(conn, &record(999_991, other))
        .await
        .unwrap();
    let s = section_pr(conn, draft).await.unwrap().unwrap();
    assert_eq!(
        (s.pr_number, s.opened_by.as_str(), s.updated_by.as_str()),
        (999_991, "zz-sec-editor", "zz-sec-other")
    );
    replace_pr_submissions(
        conn,
        Some(&[999_993]),
        &[submission(999_993, "zz-sec.example/unvoted", "c3", 3)],
    )
    .await
    .unwrap();
    assert_eq!(submissions_of(conn, 999_993).await, 1);
    record_section_pr(conn, &record(999_993, other))
        .await
        .unwrap();
    let s = section_pr(conn, draft).await.unwrap().unwrap();
    assert_eq!(
        (s.pr_number, s.opened_by.as_str()),
        (999_993, "zz-sec-other")
    );
    assert!(is_section_pr(conn, 999_991).await.unwrap());
    assert!(is_section_pr(conn, 999_993).await.unwrap());
    // Rows a scan stored before the PR was recorded became bulk: no suggestions of its author.
    assert_eq!(rows_of(conn, 999_993).await, [("contributor".into(), true)]);

    // Section PRs keep their scan rows: the history credits their links.
    assert_eq!(submissions_of(conn, 999_993).await, 1);
    replace_pr_submissions(
        conn,
        Some(&[999_991, 999_992, 999_993]),
        &[
            submission(999_991, "zz-sec.example/unvoted", "c1", 1),
            submission(999_992, "zz-sec.example/unvoted", "c2", 2),
            submission(999_993, "zz-sec.example/unvoted", "c3", 3),
        ],
    )
    .await
    .unwrap();
    for pr in [999_991, 999_992, 999_993] {
        assert_eq!(submissions_of(conn, pr).await, 1);
    }
    // Rows saved for recorded section PRs are compiled, even when the scan didn't know them.
    assert_eq!(rows_of(conn, 999_991).await, [("contributor".into(), true)]);
    assert_eq!(
        rows_of(conn, 999_992).await,
        [("contributor".into(), false)]
    );

    // Sync exclusion: the section PR isn't listed as a contributor PR.
    upsert_pr_links(
        conn,
        &[
            pr_link(999_993, "zz-sec.example/unvoted", "c0", 1),
            pr_link(999_994, "zz-sec.example/unvoted", "c1", 1),
        ],
    )
    .await
    .unwrap();
    let listed: Vec<i32> = open_pr_links(conn, ed)
        .await
        .unwrap()
        .into_iter()
        .map(|l| l.pr_number)
        .filter(|n| *n >= 999_990)
        .collect();
    assert_eq!(listed, [999_994]);
    let open: Vec<i32> = open_prs_for_key(conn, "zz-sec.example/unvoted")
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.pr_number)
        .collect();
    assert_eq!(open, [999_994]);

    // Open PR links are exported unless denied; a draft item wins over a PR copy of its link.
    upsert_pr_links(
        conn,
        &[
            pr_link(999_995, "zz-sec.example/from-pr", "c5", 5),
            pr_link(999_996, "zz-sec.example/denied-pr", "c6", 6),
        ],
    )
    .await
    .unwrap();
    let id_of =
        |links: &[OpenPrLink], key: &str| links.iter().find(|l| l.url_key == key).unwrap().id;
    let open = open_pr_links(conn, ed).await.unwrap();
    let (from_pr, denied_pr) = (
        id_of(&open, "zz-sec.example/from-pr"),
        id_of(&open, "zz-sec.example/denied-pr"),
    );
    toggle_vote(conn, VoteOn::PrLink(denied_pr), other, Verdict::Denied)
        .await
        .unwrap();
    let c = crate::prs::section_pr::collect(conn, draft, ed)
        .await
        .unwrap();
    let ours: Vec<_> = c
        .links
        .iter()
        .filter(|l| l.keys[0].starts_with("zz-sec."))
        .map(|l| (l.keys[0].as_str(), l.source))
        .collect();
    use crate::prs::section_pr::Source;
    assert_eq!(
        ours,
        [
            ("zz-sec.example/unvoted", Source::Item(unvoted)),
            ("zz-sec.example/voted", Source::Item(voted)),
            ("zz-sec.example/from-pr", Source::PrLink(from_pr)),
        ]
    );
    assert!(c.known.contains("zz-sec.example/denied-pr"));
    assert!(c.denied >= 1);

    // Recording doesn't approve PR links either.
    record_section_pr(conn, &record(999_993, ed)).await.unwrap();
    let open = open_pr_links(conn, ed).await.unwrap();
    let l = open.iter().find(|l| l.id == from_pr).unwrap();
    assert_eq!(l.accepted_by, None);

    // A ✓ on the link in a contributor PR names the approver before it moves to the item.
    let from_pr_item = insert_item(conn, &item("zz-sec.example/from-pr"))
        .await
        .unwrap();
    toggle_vote(conn, VoteOn::PrLink(from_pr), other, Verdict::Accepted)
        .await
        .unwrap();
    assert_eq!(
        vote_approvers(conn, &[from_pr_item]).await.unwrap(),
        [(from_pr_item, "zz-sec-other".to_string())].into()
    );
    // Their own vote on the item is their last word.
    toggle_vote(conn, VoteOn::Item(from_pr_item), other, Verdict::Denied)
        .await
        .unwrap();
    assert!(
        vote_approvers(conn, &[from_pr_item])
            .await
            .unwrap()
            .is_empty()
    );
    toggle_vote(conn, VoteOn::Item(from_pr_item), other, Verdict::Denied)
        .await
        .unwrap();
    assert_eq!(
        vote_approvers(conn, &[from_pr_item]).await.unwrap().len(),
        1
    );
    // Once carried over, only the item's votes count, so a cleared one stays cleared.
    diesel::update(pr_links::table.find(from_pr))
        .set(pr_links::votes_carried.eq(true))
        .execute(conn)
        .await
        .unwrap();
    assert!(
        vote_approvers(conn, &[from_pr_item])
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn sign_out_voids_older_sessions() {
    let Some(mut conn) = test_conn().await else {
        return;
    };
    let id = editor(&mut conn, "leaver", Role::Editor).await;
    let at = |secs| crate::db::Session {
        user_id: id,
        issued: chrono::Utc::now() + chrono::Duration::seconds(secs),
    };
    let old = at(-60);
    assert!(
        crate::db::session_user(&mut conn, &old)
            .await
            .unwrap()
            .is_some()
    );
    crate::db::sign_out(&mut conn, id).await.unwrap();
    assert!(
        crate::db::session_user(&mut conn, &old)
            .await
            .unwrap()
            .is_none()
    );
    // A sign-in after the logout works again.
    assert!(
        crate::db::session_user(&mut conn, &at(60))
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn editorial_prs_against_postgres() {
    let Some(mut conn) = test_conn().await else {
        return;
    };
    let conn = &mut conn;
    // Editors for open PRs: whoever merged a community PR, plus active editors and admins here.
    use crate::schema::pr_submissions::dsl as ps;
    diesel::insert_into(ps::pr_submissions)
        .values((
            ps::url_key.eq("zz-ed.example/a"),
            ps::url.eq("https://zz-ed.example/a"),
            ps::title.eq("A"),
            ps::domain.eq("zz-ed.example"),
            ps::github_login.eq("zz-contrib"),
            ps::pr_number.eq(999_801),
            ps::pr_state.eq(PrState::Merged),
            ps::pr_created_at.eq(chrono::Utc::now()),
            ps::merged_by.eq("ZZ-Merger"),
        ))
        .execute(conn)
        .await
        .unwrap();
    editor(conn, "zz-ed-active", Role::Editor).await;
    editor(conn, "zz-ed-reader", Role::Reader).await;
    let logins = editor_logins(conn).await.unwrap();
    assert!(logins.contains("zz-merger"));
    assert!(logins.contains("zz-ed-active"));
    assert!(!logins.contains("zz-ed-reader"));
    assert!(!logins.contains("zz-contrib"));

    // Turning out editorial drops the PR's links, votes included.
    let ed = editor(conn, "zz-ed-voter", Role::Editor).await;
    upsert_pr_links(conn, &[pr_link(999_802, "zz-ed.example/b", "c1", 1)])
        .await
        .unwrap();
    let id: i32 = pr_links::table
        .filter(pr_links::pr_number.eq(999_802))
        .select(pr_links::id)
        .first(conn)
        .await
        .unwrap();
    toggle_vote(conn, VoteOn::PrLink(id), ed, Verdict::Accepted)
        .await
        .unwrap();
    drop_pr_links(conn, 999_802).await.unwrap();
    let left: i64 = pr_links::table
        .filter(pr_links::pr_number.eq(999_802))
        .count()
        .get_result(conn)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn pr_link_edits_survive_the_sync() {
    let Some(mut conn) = test_conn().await else {
        return;
    };
    let conn = &mut conn;
    let ed = editor(conn, "zz-edit-editor", Role::Editor).await;
    let row = pr_link(999_901, "zz-edit.example/a", "c1", 1);
    upsert_pr_links(conn, std::slice::from_ref(&row))
        .await
        .unwrap();
    let id: i32 = pr_links::table
        .filter(pr_links::pr_number.eq(999_901))
        .select(pr_links::id)
        .first(conn)
        .await
        .unwrap();
    let mut edit = open_pr_link(conn, id).await.unwrap().unwrap();
    edit.title = "A post, without the blog's name".into();
    edit.category = "Rust Walkthroughs".into();
    update_pr_link(conn, id, &edit, ed).await.unwrap();
    // The next sync reads the PR again; the edit stays.
    upsert_pr_links(conn, &[row]).await.unwrap();
    let now = open_pr_link(conn, id).await.unwrap().unwrap();
    assert_eq!(now.title, "A post, without the blog's name");
    assert_eq!(now.category, "Rust Walkthroughs");
}

#[tokio::test]
async fn merged_pr_votes_and_collapses_carry_to_the_draft() {
    let Some(mut conn) = test_conn().await else {
        return;
    };
    let conn = &mut conn;
    let ed = editor(conn, "zz-carry", Role::Editor).await;
    let mut ids = vec![];
    for (file, n, day, published) in [
        ("9999-12-30-zz-old.md", 99_997, 30, true),
        ("9999-12-31-zz-new.md", 99_998, 31, false),
    ] {
        let date = chrono::NaiveDate::from_ymd_opt(9999, 12, day).unwrap();
        ids.push(
            upsert_issue(conn, file, Some(n), date, published)
                .await
                .unwrap(),
        );
    }
    let key = "zz-carry.example/post";
    let mut items = vec![];
    for issue_id in &ids {
        items.push(
            insert_item(
                conn,
                &NewItem {
                    issue_id: *issue_id,
                    url: format!("https://{key}"),
                    url_key: key.into(),
                    domain: "zz-carry.example".into(),
                    title: "A post".into(),
                    category: "Research".into(),
                    tags: String::new(),
                    author_github: None,
                    submitted_by: None,
                    source_key: Some(key.into()),
                },
            )
            .await
            .unwrap(),
        );
    }
    let [published_item, draft_item] = items[..] else {
        unreachable!()
    };

    upsert_pr_links(conn, &[pr_link(999_990, key, "c0ffee", 1)])
        .await
        .unwrap();
    let link: i32 = pr_links::table
        .filter(pr_links::pr_number.eq(999_990))
        .select(pr_links::id)
        .first(conn)
        .await
        .unwrap();
    toggle_vote(conn, VoteOn::PrLink(link), ed, Verdict::Accepted)
        .await
        .unwrap();
    set_pr_state(conn, 999_990, PrState::Merged).await.unwrap();
    assert_eq!(carry_pr_votes(conn).await.unwrap(), 1);

    let skipped = |item: i32| {
        use crate::schema::item_skips as s;
        s::table
            .filter(s::item_id.eq(item).and(s::editor_id.eq(ed)))
            .count()
    };
    assert_eq!(
        skipped(draft_item).get_result::<i64>(conn).await.unwrap(),
        1
    );
    assert_eq!(
        skipped(published_item)
            .get_result::<i64>(conn)
            .await
            .unwrap(),
        0,
        "published issues are left alone"
    );
    // Once per link: a second run changes nothing.
    assert_eq!(carry_pr_votes(conn).await.unwrap(), 0);
}

#[tokio::test]
async fn a_section_pr_opened_from_a_fork_is_recorded_once() {
    let Some(mut conn) = test_conn().await else {
        return;
    };
    let conn = &mut conn;
    editor(conn, "zz-forker", Role::Editor).await;
    let date = chrono::NaiveDate::from_ymd_opt(9999, 12, 29).unwrap();
    let issue = upsert_issue(conn, "9999-12-29-zz-fork.md", Some(99_996), date, false)
        .await
        .unwrap();
    let branch = "community-updates-99996";
    // A scan that read the PR before it was picked up stored a contributor's suggestion.
    replace_pr_submissions(
        conn,
        Some(&[999_980]),
        &[NewPrSubmission {
            github_login: "zz-fork-contrib".into(),
            pr_author: "zz-forker".into(),
            pr_state: PrState::Open,
            ..submission(999_980, "zz-fork.example/a", "f1", 1)
        }],
    )
    .await
    .unwrap();
    assert_eq!(
        rows_of(conn, 999_980).await,
        [("zz-fork-contrib".into(), false)]
    );
    let taken = chrono::Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap();
    // Logins are matched case-insensitively; an unknown account or issue records nothing.
    assert!(
        !adopt_fork_section_pr(conn, 999_980, branch, "c1", "nobody-zz", 99_996, None)
            .await
            .unwrap()
    );
    assert!(
        !adopt_fork_section_pr(conn, 999_980, branch, "c1", "zz-forker", 12_345_678, None)
            .await
            .unwrap()
    );
    assert!(
        adopt_fork_section_pr(
            conn,
            999_980,
            branch,
            "c1",
            "ZZ-Forker",
            99_996,
            Some(taken)
        )
        .await
        .unwrap()
    );
    assert!(
        !adopt_fork_section_pr(conn, 999_980, branch, "c1", "zz-forker", 99_996, None)
            .await
            .unwrap()
    );
    let pr = section_pr(conn, issue).await.unwrap().unwrap();
    assert_eq!(
        (pr.pr_number, pr.opened_by.as_str()),
        (999_980, "zz-forker")
    );
    // Its cutoff for late links is when the pushed links were read, not when it was found.
    assert_eq!(pr.updated_at, taken);
    assert!(pr.locks_voting());
    // Picking it up compiled the earlier rows.
    assert_eq!(rows_of(conn, 999_980).await, [("zz-forker".into(), true)]);
    // A second fork PR for the same issue waits while the first is open.
    assert!(
        !adopt_fork_section_pr(conn, 999_981, branch, "c2", "zz-forker", 99_996, None)
            .await
            .unwrap()
    );
    assert_eq!(
        section_pr(conn, issue).await.unwrap().unwrap().pr_number,
        999_980
    );
}

#[tokio::test]
async fn closing_as_accepted_after_publishing_keeps_the_voter_as_approver() {
    let Some(mut conn) = test_conn().await else {
        return;
    };
    let conn = &mut conn;
    let ann = editor(conn, "zz-acc-ann", Role::Editor).await;
    let today = chrono::Utc::now().date_naive();
    let published = upsert_issue(conn, "zz-acc-published.md", None, today, true)
        .await
        .unwrap();
    let draft = upsert_issue(
        conn,
        "9999-12-31-zz-acc.md",
        None,
        chrono::NaiveDate::from_ymd_opt(9999, 12, 31).unwrap(),
        false,
    )
    .await
    .unwrap();
    // Published under an edited link: the PR's link is only its source_key.
    let key = "zz-acc.example/x";
    let item = insert_item(
        conn,
        &NewItem {
            issue_id: published,
            url: format!("https://{key}-edited"),
            url_key: format!("{key}-edited"),
            domain: "zz-acc.example".into(),
            title: "X".into(),
            category: "Research".into(),
            tags: String::new(),
            author_github: None,
            submitted_by: None,
            source_key: Some(key.into()),
        },
    )
    .await
    .unwrap();
    upsert_pr_links(conn, &[pr_link(999_970, key, "a1", 1)])
        .await
        .unwrap();
    let link = open_pr_links(conn, ann)
        .await
        .unwrap()
        .into_iter()
        .find(|l| l.url_key == key)
        .unwrap();
    toggle_vote(conn, VoteOn::PrLink(link.id), ann, Verdict::Accepted)
        .await
        .unwrap();
    let approver = async |conn: &mut Conn| vote_approvers(conn, &[item]).await.unwrap();
    assert_eq!(
        approver(conn).await,
        [(item, "zz-acc-ann".to_string())].into()
    );

    // Closed as accepted once the link is out: nothing goes into the next draft, and Ann's ✓
    // keeps counting for the published link.
    assert_eq!(
        add_closed_pr_links(conn, 999_970, ann).await.unwrap(),
        Some(ClosedLinks {
            added: 0,
            elsewhere: 1
        })
    );
    assert!(
        draft_items(conn, draft, ann)
            .await
            .unwrap()
            .iter()
            .all(|i| i.url_key != key)
    );
    assert_eq!(
        approver(conn).await,
        [(item, "zz-acc-ann".to_string())].into()
    );

    // Also in the draft: the votes go to the draft item, so it's not counted as elsewhere.
    insert_item(
        conn,
        &NewItem {
            issue_id: draft,
            url: format!("https://{key}"),
            url_key: key.into(),
            domain: "zz-acc.example".into(),
            title: "X".into(),
            category: "Research".into(),
            tags: String::new(),
            author_github: None,
            submitted_by: None,
            source_key: Some(key.into()),
        },
    )
    .await
    .unwrap();
    upsert_pr_links(conn, &[pr_link(999_968, key, "a3", 1)])
        .await
        .unwrap();
    assert_eq!(
        add_closed_pr_links(conn, 999_968, ann).await.unwrap(),
        Some(ClosedLinks {
            added: 0,
            elsewhere: 0
        })
    );

    // A ✓ cast days after an issue came out (a later tidy-up) doesn't count for it.
    let old_key = "zz-acc.example/old";
    let old_issue = upsert_issue(
        conn,
        "zz-acc-old.md",
        None,
        today - chrono::Days::new(3),
        true,
    )
    .await
    .unwrap();
    let old_item = insert_item(
        conn,
        &NewItem {
            issue_id: old_issue,
            url: format!("https://{old_key}"),
            url_key: old_key.into(),
            domain: "zz-acc.example".into(),
            title: "Old".into(),
            category: "Research".into(),
            tags: String::new(),
            author_github: None,
            submitted_by: None,
            source_key: Some(old_key.into()),
        },
    )
    .await
    .unwrap();
    upsert_pr_links(conn, &[pr_link(999_969, old_key, "a2", 1)])
        .await
        .unwrap();
    let old_link = open_pr_links(conn, ann)
        .await
        .unwrap()
        .into_iter()
        .find(|l| l.url_key == old_key)
        .unwrap();
    toggle_vote(conn, VoteOn::PrLink(old_link.id), ann, Verdict::Accepted)
        .await
        .unwrap();
    assert!(vote_approvers(conn, &[old_item]).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_first_merge_names_the_approver() {
    let Some(mut conn) = test_conn().await else {
        return;
    };
    let conn = &mut conn;
    let draft = upsert_issue(
        conn,
        "9999-12-29-zz-mrg.md",
        None,
        chrono::NaiveDate::from_ymd_opt(9999, 12, 29).unwrap(),
        false,
    )
    .await
    .unwrap();
    let key = "zz-mrg.example/x";
    insert_item(
        conn,
        &NewItem {
            issue_id: draft,
            url: format!("https://{key}"),
            url_key: key.into(),
            domain: "zz-mrg.example".into(),
            title: "X".into(),
            category: "Research".into(),
            tags: String::new(),
            author_github: None,
            submitted_by: None,
            source_key: Some(key.into()),
        },
    )
    .await
    .unwrap();
    // Opened first but merged last: the other merger approved it first.
    let merged = |pr: i32, opened: u32, merged_day: u32, by: &str| NewPrSubmission {
        pr_state: PrState::Merged,
        merged_by: Some(by.into()),
        pr_merged_at: Some(
            chrono::Utc
                .with_ymd_and_hms(2026, 12, merged_day, 0, 0, 0)
                .unwrap(),
        ),
        ..submission(pr, key, &format!("m{pr}"), opened)
    };
    replace_pr_submissions(
        conn,
        Some(&[999_960, 999_961]),
        &[
            merged(999_960, 1, 6, "zz-mrg-late"),
            merged(999_961, 2, 3, "zz-mrg-early"),
        ],
    )
    .await
    .unwrap();
    let rows = history(conn, HistoryBy::Domain("zz-mrg.example"), None, 10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].approver.as_deref(), Some("zz-mrg-early"));

    // An editor's bulk PR carried by another editor's PR: GitHub marks it merged, with no
    // merger, in the same second. The carrying PR names the approver. Both count as editors by
    // having merged other PRs.
    let merged_other = |pr: i32, by: &str| NewPrSubmission {
        pr_state: PrState::Merged,
        merged_by: Some(by.into()),
        ..submission(pr, "zz-mrg.example/other", &format!("m{pr}"), 1)
    };
    replace_pr_submissions(
        conn,
        Some(&[999_962, 999_963]),
        &[
            merged_other(999_962, "zz-mrg-editor"),
            merged_other(999_963, "zz-mrg-batcher"),
        ],
    )
    .await
    .unwrap();
    let at = |h| Some(chrono::Utc.with_ymd_and_hms(2026, 12, 3, h, 0, 0).unwrap());
    replace_pr_submissions(
        conn,
        Some(&[999_960, 999_961]),
        &[
            NewPrSubmission {
                github_login: "zz-mrg-batcher".into(),
                pr_author: "zz-mrg-batcher".into(),
                pr_state: PrState::Merged,
                bulk: true,
                pr_merged_at: at(1),
                ..submission(999_960, key, "c1", 1)
            },
            NewPrSubmission {
                github_login: "zz-mrg-contrib".into(),
                pr_author: "zz-mrg-editor".into(),
                pr_state: PrState::Merged,
                merged_by: Some("zz-mrg-merger".into()),
                pr_merged_at: at(1),
                ..submission(999_961, key, "c1", 2)
            },
        ],
    )
    .await
    .unwrap();
    let carried = history(conn, HistoryBy::Domain("zz-mrg.example"), None, 10)
        .await
        .unwrap();
    assert_eq!(carried[0].approver.as_deref(), Some("zz-mrg-editor"));
}

#[tokio::test]
async fn only_an_editor_author_approves_a_pr_merged_with_other_commits() {
    let Some(mut conn) = test_conn().await else {
        return;
    };
    let conn = &mut conn;
    let draft = upsert_issue(
        conn,
        "9999-12-28-zz-fix.md",
        None,
        chrono::NaiveDate::from_ymd_opt(9999, 12, 28).unwrap(),
        false,
    )
    .await
    .unwrap();
    for key in [
        "zz-fix.example/fixup",
        "zz-fix.example/batch",
        "zz-fix.example/outsider",
        "zz-fix.example/bulk",
    ] {
        insert_item(
            conn,
            &NewItem {
                issue_id: draft,
                url: format!("https://{key}"),
                url_key: key.into(),
                domain: "zz-fix.example".into(),
                title: key.into(),
                category: "Research".into(),
                tags: String::new(),
                author_github: None,
                submitted_by: None,
                source_key: Some(key.into()),
            },
        )
        .await
        .unwrap();
    }
    // An editor pushed a fixup onto a contributor's PR and merged it; another editor's PR carried
    // a contributor's commit. Both editors have merged PRs, the contributor hasn't.
    let merged = |pr: i32, key: &str, login: &str, author: &str, by: &str| NewPrSubmission {
        github_login: login.into(),
        pr_author: author.into(),
        pr_state: PrState::Merged,
        merged_by: Some(by.into()),
        ..submission(pr, key, &format!("f{pr}"), 1)
    };
    replace_pr_submissions(
        conn,
        Some(&[999_950, 999_951, 999_953, 999_954]),
        &[
            merged(
                999_950,
                "zz-fix.example/fixup",
                "zz-fix-editor",
                "zz-fix-contrib",
                "zz-fix-editor",
            ),
            merged(
                999_951,
                "zz-fix.example/batch",
                "zz-fix-contrib",
                "zz-fix-batcher",
                "zz-fix-editor",
            ),
            // Someone's PR that carries a contributor's commit, but they're no editor.
            merged(
                999_953,
                "zz-fix.example/outsider",
                "zz-fix-contrib",
                "zz-fix-outsider",
                "zz-fix-editor",
            ),
            // A contributor's own commit adding many links: bulk, but they're no editor.
            NewPrSubmission {
                bulk: true,
                ..merged(
                    999_954,
                    "zz-fix.example/bulk",
                    "zz-fix-bulker",
                    "zz-fix-bulker",
                    "zz-fix-editor",
                )
            },
        ],
    )
    .await
    .unwrap();
    // The batcher counts as an editor once they've merged something.
    replace_pr_submissions(
        conn,
        Some(&[999_952]),
        &[merged(
            999_952,
            "zz-fix.example/other",
            "zz-fix-x",
            "zz-fix-x",
            "zz-fix-batcher",
        )],
    )
    .await
    .unwrap();
    let rows = history(conn, HistoryBy::Domain("zz-fix.example"), None, 10)
        .await
        .unwrap();
    let approver = |title: &str| {
        rows.iter()
            .find(|h| h.title == title)
            .and_then(|h| h.approver.clone())
    };
    assert_eq!(
        approver("zz-fix.example/fixup").as_deref(),
        Some("zz-fix-editor"),
        "{rows:?}"
    );
    assert_eq!(
        approver("zz-fix.example/batch").as_deref(),
        Some("zz-fix-batcher")
    );
    assert_eq!(
        approver("zz-fix.example/outsider").as_deref(),
        Some("zz-fix-editor")
    );
    assert_eq!(
        approver("zz-fix.example/bulk").as_deref(),
        Some("zz-fix-editor")
    );
    let editors: Vec<String> = editor_summaries(conn, EditorSort::Approved)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.login)
        .collect();
    assert!(editors.contains(&"zz-fix-editor".to_string()));
    assert!(!editors.contains(&"zz-fix-bulker".to_string()));
}

#[tokio::test]
async fn links_submitted_after_the_section_pr_move_to_the_next_draft() {
    let Some(mut conn) = test_conn().await else {
        return;
    };
    let conn = &mut conn;
    let ed = editor(conn, "zz-late-editor", Role::Editor).await;
    let day = chrono::NaiveDate::MAX;
    let published = upsert_issue(
        conn,
        "9999-12-24-zz-late.md",
        Some(99_990),
        day - chrono::Days::new(7),
        false,
    )
    .await
    .unwrap();
    let pushed = chrono::Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap();
    record_section_pr(
        conn,
        &NewSectionPr {
            issue_id: published,
            pr_number: 999_981,
            branch: "zz-late",
            editor_id: ed,
            head_sha: "abc",
            taken_at: pushed,
        },
    )
    .await
    .unwrap();

    let add = async |conn: &mut Conn, key: &str, by: Option<i32>, hours: i64| {
        let id = insert_item(
            conn,
            &NewItem {
                issue_id: published,
                url: format!("https://{key}"),
                url_key: key.into(),
                domain: "zz-late.example".into(),
                title: key.into(),
                category: "Research".into(),
                tags: String::new(),
                author_github: None,
                submitted_by: by,
                source_key: Some(key.into()),
            },
        )
        .await
        .unwrap();
        diesel::sql_query("UPDATE items SET created_at = $1 WHERE id = $2")
            .bind::<diesel::sql_types::Timestamptz, _>(pushed + chrono::Duration::hours(hours))
            .bind::<diesel::sql_types::Int4, _>(id)
            .execute(conn)
            .await
            .unwrap();
        id
    };
    let early = add(conn, "zz-late.example/early", Some(ed), -1).await;
    let late = add(conn, "zz-late.example/late", Some(ed), 1).await;
    let imported = add(conn, "zz-late.example/imported", None, 1).await;
    let kept = add(conn, "zz-late.example/kept", Some(ed), 1).await;
    let twice = add(conn, "zz-late.example/twice", Some(ed), 1).await;
    let denied = add(conn, "zz-late.example/denied", Some(ed), 1).await;
    let edited = add(conn, "zz-late.example/edited", Some(ed), 1).await;
    diesel::sql_query("UPDATE items SET url_key = 'zz-late.example/edited-new' WHERE id = $1")
        .bind::<diesel::sql_types::Int4, _>(edited)
        .execute(conn)
        .await
        .unwrap();
    toggle_vote(conn, VoteOn::Item(late), ed, Verdict::Accepted)
        .await
        .unwrap();
    toggle_vote(conn, VoteOn::Item(denied), ed, Verdict::Denied)
        .await
        .unwrap();

    // Published without the late links; before the next draft exists, nothing can move.
    upsert_issue(
        conn,
        "9999-12-24-zz-late.md",
        Some(99_990),
        day - chrono::Days::new(7),
        true,
    )
    .await
    .unwrap();
    mark_dropped(conn, published, &["zz-late.example/kept".into()])
        .await
        .unwrap();
    assert_eq!(carry_late_links(conn).await.unwrap(), 0);

    let draft = upsert_issue(conn, "9999-12-31-zz-late.md", Some(99_991), day, false)
        .await
        .unwrap();
    // Already in the next draft, the second also under the link's original key.
    for key in ["zz-late.example/twice", "zz-late.example/edited"] {
        insert_item(
            conn,
            &NewItem {
                issue_id: draft,
                url: format!("https://{key}"),
                url_key: key.into(),
                domain: "zz-late.example".into(),
                title: key.into(),
                category: "Research".into(),
                tags: String::new(),
                author_github: None,
                submitted_by: Some(ed),
                source_key: None,
            },
        )
        .await
        .unwrap();
    }
    // While twix's section PR isn't merged, the issue may have come out another way.
    set_section_pr_state(conn, 999_981, PrState::Closed)
        .await
        .unwrap();
    assert_eq!(carry_late_links(conn).await.unwrap(), 0);
    set_section_pr_state(conn, 999_981, PrState::Merged)
        .await
        .unwrap();
    assert_eq!(carry_late_links(conn).await.unwrap(), 1);
    assert_eq!(carry_late_links(conn).await.unwrap(), 0);

    let where_is = async |conn: &mut Conn, id: i32| -> (i32, bool) {
        items::table
            .find(id)
            .select((items::issue_id, items::dropped))
            .first(conn)
            .await
            .unwrap()
    };
    assert_eq!(where_is(conn, late).await, (draft, false));
    assert_eq!(where_is(conn, early).await, (published, true));
    assert_eq!(where_is(conn, imported).await, (published, true));
    assert_eq!(where_is(conn, kept).await, (published, false));
    assert_eq!(where_is(conn, twice).await, (published, true));
    assert_eq!(where_is(conn, denied).await, (published, true));
    assert_eq!(where_is(conn, edited).await, (published, true));
    let votes: i64 = ratings::table
        .filter(ratings::item_id.eq(late))
        .count()
        .get_result(conn)
        .await
        .unwrap();
    assert_eq!(votes, 1);
}
