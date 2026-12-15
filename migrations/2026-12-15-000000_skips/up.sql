-- Entries an editor skipped: private view state, never counted anywhere.
-- CASCADE: unlike votes, a skip must never block deleting what it points at.
CREATE TABLE item_skips (
    item_id INT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    editor_id INT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (item_id, editor_id)
);

CREATE TABLE pr_link_skips (
    pr_link_id INT NOT NULL REFERENCES pr_links(id) ON DELETE CASCADE,
    editor_id INT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (pr_link_id, editor_id)
);
