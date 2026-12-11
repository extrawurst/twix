-- github_login is stored lowercase; github_id is bound on first login, since handles can be renamed.
-- reader: view only; editor: submit/rate/edit/close PRs; admin: editor + jobs + users.
-- Users are deactivated, never deleted: their votes and history stay attributed.
CREATE TABLE users (
    id SERIAL PRIMARY KEY,
    github_login TEXT NOT NULL UNIQUE,
    github_id BIGINT UNIQUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    role TEXT NOT NULL DEFAULT 'editor' CHECK (role IN ('reader', 'editor', 'admin')),
    deactivated_at TIMESTAMPTZ,
    deactivated_by INT REFERENCES users (id),
    -- Sessions issued before this are void, so logout ends copied cookies too.
    signed_out_at TIMESTAMPTZ,
    CONSTRAINT users_deactivated_check CHECK ((deactivated_at IS NULL) = (deactivated_by IS NULL))
);

-- One row per TWIR issue file; the draft is the unpublished one.
CREATE TABLE issues (
    id SERIAL PRIMARY KEY,
    source_file TEXT NOT NULL UNIQUE,
    number INT,
    date DATE NOT NULL,
    published BOOLEAN NOT NULL DEFAULT false
);
CREATE INDEX issues_date ON issues (date);

-- Ratings, submissions and edits only exist here, not in the repo: deleting an issue or item
-- that carries them must fail instead of cascading.
CREATE TABLE items (
    id SERIAL PRIMARY KEY,
    issue_id INT NOT NULL REFERENCES issues(id) ON DELETE RESTRICT,
    url TEXT NOT NULL,
    -- Normalized form used for duplicate detection (see links::canonical).
    url_key TEXT NOT NULL,
    domain TEXT NOT NULL,
    title TEXT NOT NULL,
    category TEXT NOT NULL,
    -- Raw prefix tags as in the markdown, e.g. "[video] [series]".
    tags TEXT NOT NULL DEFAULT '',
    author_github TEXT,
    -- NULL for items imported from the repo.
    submitted_by INT REFERENCES users(id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    edited_by INT REFERENCES users(id),
    edited_at TIMESTAMPTZ,
    -- Left out of its published issue's markdown (denied, or dropped by editors).
    dropped BOOLEAN NOT NULL DEFAULT false,
    -- The key it was imported or submitted with; edits change url_key but never this, so a
    -- re-import doesn't add the original link again.
    source_key TEXT,
    UNIQUE (issue_id, url_key),
    CONSTRAINT items_edited_check CHECK ((edited_at IS NULL) = (edited_by IS NULL))
);
CREATE INDEX items_url_key ON items (url_key);
CREATE INDEX items_issue_source_key ON items (issue_id, source_key);
CREATE INDEX items_domain ON items (domain);
CREATE INDEX items_author ON items (author_github);

CREATE TABLE ratings (
    item_id INT NOT NULL REFERENCES items(id) ON DELETE RESTRICT,
    editor_id INT NOT NULL REFERENCES users(id),
    verdict TEXT NOT NULL CHECK (verdict IN ('accepted', 'denied')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (item_id, editor_id)
);

-- Link submissions recovered from rust-lang/this-week-in-rust PRs. Derived from GitHub, so
-- re-scans may update these rows; twix's own data (items, ratings) is never touched.
-- Outcome is not stored: "accepted" = the link was published, which items already knows.
-- `bulk`: the commit added many links at once, i.e. an editor compiling links, not a submission.
CREATE TABLE pr_submissions (
    id SERIAL PRIMARY KEY,
    url_key TEXT NOT NULL,
    url TEXT NOT NULL,
    title TEXT NOT NULL,
    domain TEXT NOT NULL,
    github_login TEXT NOT NULL,
    pr_number INT NOT NULL,
    pr_state TEXT NOT NULL
        CONSTRAINT pr_submissions_pr_state_check CHECK (pr_state IN ('OPEN', 'MERGED', 'CLOSED')),
    -- Last comment on a closed PR by someone other than its author, usually the editor's reason.
    reason TEXT,
    pr_created_at TIMESTAMPTZ NOT NULL,
    pr_author TEXT NOT NULL DEFAULT '',
    merged_by TEXT,
    bulk BOOLEAN NOT NULL DEFAULT false,
    -- The commit that added the link, so a section PR can replay it with its original author.
    commit_oid TEXT,
    UNIQUE (url_key, pr_number)
);
CREATE INDEX pr_submissions_domain ON pr_submissions (domain);
CREATE INDEX pr_submissions_login ON pr_submissions (github_login);

CREATE TABLE app_state (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- Links proposed by open PRs, so editors can vote before a merge. Rows and votes outlive the PR:
-- votes move onto the draft item once it merges.
CREATE TABLE pr_links (
    id SERIAL PRIMARY KEY,
    pr_number INT NOT NULL,
    pr_title TEXT NOT NULL,
    pr_author TEXT NOT NULL,
    pr_created_at TIMESTAMPTZ NOT NULL,
    pr_state TEXT NOT NULL DEFAULT 'OPEN' CHECK (pr_state IN ('OPEN', 'MERGED', 'CLOSED')),
    url TEXT NOT NULL,
    url_key TEXT NOT NULL,
    domain TEXT NOT NULL,
    title TEXT NOT NULL,
    category TEXT NOT NULL,
    tags TEXT NOT NULL DEFAULT '',
    author_github TEXT,
    synced_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- The draft file the PR adds to, to spot PRs for an already published issue.
    draft_file TEXT,
    -- Votes are carried to the draft once, so clearing them later sticks.
    votes_carried BOOLEAN NOT NULL DEFAULT false,
    commit_oid TEXT,
    -- An editor's fix to a contributor's link; the open-PR sync keeps it instead of re-reading the PR.
    edited_by INT REFERENCES users(id),
    edited_at TIMESTAMPTZ,
    UNIQUE (pr_number, url_key),
    CONSTRAINT pr_links_edited_check CHECK ((edited_at IS NULL) = (edited_by IS NULL))
);
CREATE INDEX pr_links_state ON pr_links (pr_state);
CREATE INDEX pr_links_url_key ON pr_links (url_key);

CREATE TABLE pr_link_ratings (
    pr_link_id INT NOT NULL REFERENCES pr_links(id) ON DELETE RESTRICT,
    editor_id INT NOT NULL REFERENCES users(id),
    verdict TEXT NOT NULL CHECK (verdict IN ('accepted', 'denied')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (pr_link_id, editor_id)
);

-- PRs an editor closed with a standard response: the paper trail for those writes.
CREATE TABLE pr_closures (
    id SERIAL PRIMARY KEY,
    pr_number INT NOT NULL,
    closed_by INT NOT NULL REFERENCES users(id),
    response TEXT NOT NULL CHECK (response IN ('accepted', 'not-accepted')),
    comment_url TEXT NOT NULL,
    closed_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX pr_closures_pr_number ON pr_closures (pr_number);

-- PRs editors opened from twix to set an issue's community section; the newest per issue is
-- current. Rows are kept so every such PR number stays out of the PR history scan and the
-- open-PR list.
CREATE TABLE section_prs (
    id SERIAL PRIMARY KEY,
    issue_id INT NOT NULL REFERENCES issues(id) ON DELETE RESTRICT,
    pr_number INT NOT NULL UNIQUE,
    branch TEXT NOT NULL,
    opened_by INT NOT NULL REFERENCES users(id),
    updated_by INT NOT NULL REFERENCES users(id),
    opened_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    head_sha TEXT NOT NULL,
    -- Kept in step with GitHub by the open-PR sync; voting is locked unless the latest is CLOSED.
    state TEXT NOT NULL DEFAULT 'OPEN' CHECK (state IN ('OPEN', 'MERGED', 'CLOSED'))
);
