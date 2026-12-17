diesel::table! {
    users (id) {
        id -> Int4,
        github_login -> Text,
        github_id -> Nullable<Int8>,
        created_at -> Timestamptz,
        role -> Text,
        deactivated_at -> Nullable<Timestamptz>,
        deactivated_by -> Nullable<Int4>,
        signed_out_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    issues (id) {
        id -> Int4,
        source_file -> Text,
        number -> Nullable<Int4>,
        date -> Date,
        published -> Bool,
    }
}

diesel::table! {
    items (id) {
        id -> Int4,
        issue_id -> Int4,
        url -> Text,
        url_key -> Text,
        domain -> Text,
        title -> Text,
        category -> Text,
        tags -> Text,
        author_github -> Nullable<Text>,
        submitted_by -> Nullable<Int4>,
        created_at -> Timestamptz,
        edited_by -> Nullable<Int4>,
        edited_at -> Nullable<Timestamptz>,
        dropped -> Bool,
        source_key -> Nullable<Text>,
    }
}

diesel::table! {
    ratings (item_id, editor_id) {
        item_id -> Int4,
        editor_id -> Int4,
        verdict -> Text,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    pr_links (id) {
        id -> Int4,
        pr_number -> Int4,
        pr_title -> Text,
        pr_author -> Text,
        pr_created_at -> Timestamptz,
        pr_state -> Text,
        url -> Text,
        url_key -> Text,
        domain -> Text,
        title -> Text,
        category -> Text,
        tags -> Text,
        author_github -> Nullable<Text>,
        synced_at -> Timestamptz,
        draft_file -> Nullable<Text>,
        votes_carried -> Bool,
        commit_oid -> Nullable<Text>,
        edited_by -> Nullable<Int4>,
        edited_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    pr_link_ratings (pr_link_id, editor_id) {
        pr_link_id -> Int4,
        editor_id -> Int4,
        verdict -> Text,
        created_at -> Timestamptz,
    }
}

diesel::joinable!(items -> issues (issue_id));
diesel::joinable!(ratings -> items (item_id));
diesel::joinable!(ratings -> users (editor_id));
diesel::joinable!(pr_link_ratings -> pr_links (pr_link_id));
diesel::joinable!(pr_link_ratings -> users (editor_id));

diesel::table! {
    item_skips (item_id, editor_id) {
        item_id -> Int4,
        editor_id -> Int4,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    pr_link_skips (pr_link_id, editor_id) {
        pr_link_id -> Int4,
        editor_id -> Int4,
        created_at -> Timestamptz,
    }
}
diesel::allow_tables_to_appear_in_same_query!(
    users,
    issues,
    items,
    ratings,
    pr_links,
    pr_link_ratings
);

diesel::table! {
    pr_submissions (id) {
        id -> Int4,
        url_key -> Text,
        url -> Text,
        title -> Text,
        domain -> Text,
        github_login -> Text,
        pr_number -> Int4,
        pr_state -> Text,
        reason -> Nullable<Text>,
        pr_created_at -> Timestamptz,
        pr_author -> Text,
        merged_by -> Nullable<Text>,
        bulk -> Bool,
        commit_oid -> Nullable<Text>,
        pr_merged_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    app_state (key) {
        key -> Text,
        value -> Text,
    }
}

diesel::table! {
    pr_closures (id) {
        id -> Int4,
        pr_number -> Int4,
        closed_by -> Int4,
        response -> Text,
        comment_url -> Text,
        closed_at -> Timestamptz,
    }
}

diesel::joinable!(pr_closures -> users (closed_by));
diesel::allow_tables_to_appear_in_same_query!(pr_closures, users);

diesel::table! {
    section_prs (id) {
        id -> Int4,
        issue_id -> Int4,
        pr_number -> Int4,
        branch -> Text,
        opened_by -> Int4,
        updated_by -> Int4,
        opened_at -> Timestamptz,
        updated_at -> Timestamptz,
        head_sha -> Text,
        state -> Text,
    }
}
