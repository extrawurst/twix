-- When GitHub merged the PR: the first merge of a link names its approver.
-- Filled by the next full PR scan (just scan-prs --full); until then order by creation.
ALTER TABLE pr_submissions ADD COLUMN pr_merged_at TIMESTAMPTZ;
