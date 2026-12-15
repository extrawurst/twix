-- A vote now also skips the entry for the voter; fold away what was rated before.
INSERT INTO item_skips (item_id, editor_id)
SELECT r.item_id, r.editor_id
FROM ratings r
JOIN items it ON it.id = r.item_id
JOIN issues i ON i.id = it.issue_id
WHERE NOT i.published
ON CONFLICT DO NOTHING;

INSERT INTO pr_link_skips (pr_link_id, editor_id)
SELECT r.pr_link_id, r.editor_id
FROM pr_link_ratings r
JOIN pr_links p ON p.id = r.pr_link_id
WHERE p.pr_state = 'OPEN'
ON CONFLICT DO NOTHING;
