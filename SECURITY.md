# Security

What twix does with your GitHub account and its data, and where to check it in the code.

## What twix writes to GitHub

Two things, both in the TWIR repo and both as the editor who asked for them. The repo is
`github::repo()` in `src/github.rs`: `rust-lang/this-week-in-rust`, or `TWIR_REPO` when testing
on a fork.

### Closing a PR

A comment, then a close, on a pull request. Both writes are in one function, `close` in
`src/prs/close_pr.rs`, and run only:

1. after an editor picks a standard reply on a confirm page and signs in with GitHub again;
2. for a PR twix has listed as a community-link PR (`store::pr_is_known`) and that isn't a
   section PR, never twice at once;
3. after re-fetching the PR: it must be in the TWIR repo, still open, and at the head commit
   the editor reviewed;
4. if the editor's own GitHub account has triage, push, maintain or admin access to the repo.

The comment goes first and the close only follows if it worked. A retry reuses the same reply
if the editor already posted it on that PR; the other standard reply doesn't count. The client follows no redirects (`github::write::client`). The texts are in
`responses/`.

### The section PR

Git objects, one branch and one PR that set the draft file's community section to the export. All
writes are in one function, `open` in `src/prs/section_pr/open.rs`:

- one tree and one commit (`POST /git/trees`, `POST /git/commits`), the editor's own, that
  change only `draft/{the draft file}`. Its parents are the default branch's head and the head
  of each open contributor PR whose links are all in the section and whose diff only adds
  those links to this draft file (as `tools/submerge` in the TWIR repo), so GitHub marks those
  PRs merged once the section PR merges and nothing else they changed is lost. No commit is
  written under anyone else's name;
- the ref `refs/heads/community-updates-{issue number}`, created or force-updated. A force-update
  only happens while the branch head is still the commit twix pushed last (saved in `app_state`
  right after the push, and in `section_prs.head_sha`); otherwise nothing is written. No other
  ref is ever written, the default branch included (a test checks every write the run makes);
- `POST /pulls` from that branch into the default branch, only if no PR from it is open.

Until the GitHub App may write to the TWIR repo, the same commit and ref go to the editor's own
fork instead (`{login}/{repo name}`, `section_pr::Target`), and there is no `POST /pulls`: the
editor opens the PR on GitHub from a prefilled link. The TWIR repo is then only read, with the
server token. The open-PR sync records that PR as the section PR only if the fork's owner opened
it, its head is the commit twix pushed to that fork, and no other section PR for the issue is
open; a PR from that branch by anyone else blocks the run. The scan for contributor links skips
section branches in editors' forks, recorded or not. Voting only locks once the sync has
recorded the PR.

They run only:

1. after an editor or admin reviews the preview (`/community/section-pr`), confirms and signs in
   with GitHub again, never twice at once;
2. if the stored GitHub App check shows contents and pull requests write access, or, for a fork,
   if the fork's parent is the TWIR repo and the app is installed on it with contents write
   (`GET /user/installations`);
3. if the editor's own GitHub account has push access to the repo or fork (`GET /repos/{repo}`);
4. if everything that would be written still matches the preview (a fingerprint of it travels in
   the encrypted sign-in cookie), the draft file has its community section, and every link in it
   is known to twix;
5. if no branch name, commit message or PR text mentions twix;
6. if no other section PR for the issue is still open.

All reads come before the first write, and the ref only moves once the commit exists. The
client follows no redirects. Only after GitHub accepted everything does twix record the PR in
`section_prs`. Recording approves nothing: once the PR merges, the PR history scan credits the
links nobody voted on to the PR's author, as for any editor's batch PR.

## Your GitHub token

- **Obtained** in `auth::callback` (`src/auth.rs`) when you sign in. It is never stored in the
  database or a cookie, and never logged. It stays in memory for that one request, or for the
  background job it starts.
- **Used for**, depending on why you signed in: `GET /user` to identify you, then one of:
  - the GitHub App check (`github::app::diagnose`, `github::app::fork_missing`): which
    installations of the app you can see, and whether your fork can take the section branch;
  - one PR close (`close_pr::close`): the requests above, the reads they're checked with (the
    PR, your access via `GET /repos/{repo}`, the PR's comments), and nothing else;
  - one section PR (`open` in `section_pr/open.rs`): the requests above plus the reads they're
    built from.
    Through a fork, your token only reads the fork and the app's installation on it
    (`GET /repos/{fork}`, `/user/installations`, `/user/installations/{id}/repositories`) and
    writes to it; the TWIR repo and the fork's branch are read with the server token, or without
    one when `GITHUB_TOKEN` is unset (GitHub then allows 60 requests an hour);
  - an admin's PR history scan (`history::graphql_page`): GraphQL reads of the repo's PRs.
- Every GitHub API request is built in `src/github.rs` or its `write` module (the OAuth sign-in
  exchange aside). Outside `write`, it only offers GETs (`github::request`) and one GraphQL read
  whose query is fixed there (`github::pr_history`).
  `Auth::User` marks the requests that carry your token: `grep -rn "Auth::User" src`. Every write
  is one of the functions in `src/github/write.rs` (create a tree, a commit or a branch,
  force-move a branch, open a PR, comment, close a PR), each sent with your token. They run
  only through a `write::Writer`, which is built in two places, `close_pr::close` and
  `open` in `section_pr/open.rs`: `grep -rn "write::Writer" src`.
- The optional server `GITHUB_TOKEN` (`Auth::Public`) is only sent with reads of public data, to
  raise rate limits: GET requests such as the section PR preview and the `GET /users/{login}`
  lookup when an admin adds a user, and the GraphQL reads of the PR history scan that starts on
  its own when a section PR merges, retried hourly until one succeeds (GraphQL needs a token, so without one
  that scan is skipped and logged). It only runs after an admin's first scan, so it never
  reads the whole history.
  Use a fine-grained token with "Public repositories (read-only)" and no permissions. If GitHub
  rejects it (401, or a 403 that isn't a rate limit, on the token check; a 401 on the PR scan
  also counts), twix stops sending it, reads unauthenticated, and shows "GitHub token
  rejected" in the top bar; it re-checks every 10 minutes and after a failed sync (`github::check_token`). The one
  exception is the CLI: `just scan-prs` sets it to your own `gh` token and runs the PR scan
  with it.
- **GitHub App permissions**: Pull requests: read & write, to comment on, close and open PRs.
  Contents: read & write, to push the section PR's branch. Metadata read is implied. A user
  token can do whatever both the app's permissions and your own access allow, in repos where the
  app is installed. twix only makes the requests listed above.

## Who can do what

- Every route but those in `PUBLIC` (`src/main.rs`) sits behind `auth::members_only`: only active
  users on the list get through: added by an admin, or seeded from `EDITOR_WHITELIST` (as
  editors) while no user exists. The test `members_only_routes_refuse_strangers` sweeps
  every member route without a session and with a forged one.
- Roles (`db::Role`), checked per handler by extractors in `src/auth.rs`:
  - `SignedIn`, any role. Readers can browse.
  - `CanEdit`, editors and admins: vote, collapse (only for themselves), submit
    links, edit draft and open-PR links, close PRs, open the section PR, run the GitHub App check, sync the
    open PRs now (only with the server token).
  - `IsAdmin`, admins only: manage users, run the import, start the PR scan.
- Deactivating a user (`db::deactivate`, admins only, not yourself) takes effect on their next
  request. They can't sign in anymore and their votes stop counting. Their history stays.

## Sessions and the browser

- The session is a private (encrypted and authenticated) cookie holding `{user id}.{issued at}`,
  keyed by `SESSION_KEY`. It is `HttpOnly`, `SameSite=Lax`, and `Secure` over https. twix refuses
  it 30 days after it was issued (the cookie itself is a browser-session cookie), and the user is
  re-read from the database on every request.
- Logout sets `users.signed_out_at`, which voids every session of that user issued before it,
  on all devices, including copied cookies. A browser still holding such a cookie gets it
  cleared on its next visit.
- Visits without a session cookie don't reach the database, apart from the GitHub sign-in
  callback. A cookie of an ended session is looked up once, then cleared.
- The OAuth `state` parameter is checked against a private cookie.
- `guard` in `src/main.rs` refuses cross-site writes (CSRF) via `Sec-Fetch-Site`, or `Origin`
  when that header is missing. It also sets CSP, HSTS, `X-Frame-Options: DENY`, `nosniff` and a
  referrer policy.
- Analytics (Fathom) load on the public landing page only (`templates/landing.html`).

## Untrusted input

- **PR content** is fetched with git into a bare repo (`src/twir/git.rs`) and never checked out. twix
  only reads the lines that commits added (`git log -p`). git runs with timeouts and never
  prompts for credentials.
- **Section PR**: contributors' commits come along untouched, as parents of the section commit.
  Its own message only names the merged PRs by number and author login; the preview shows them
  escaped like everything else.
- **Markdown parsing**: lines over 2000 bytes or containing NUL are ignored (`twir::item_line`).
  At most 50 links are taken from one open PR (`src/prs/open_prs.rs`).
- **URLs**: every link URL that twix stores went through `links::parse`, which only accepts
  http(s). The other stored URL, `pr_closures.comment_url`, comes from GitHub's API response.
- **HTML**: askama templates escape everything. The one `|safe` (`templates/submit.html`)
  inserts a fragment that askama rendered itself.
- **SQL**: values are always bound. SQL built with `format!` only interpolates compile-time
  constants (see the header of `src/store/credit.rs`).
- **Link fetching** (`src/links/fetch.rs`): to read a submitted link's title, twix fetches it, but only
  from public IP addresses, on ports 80 and 443, through http(s), with no proxy. The check runs
  on DNS answers and on every redirect hop, with at most 10 redirects, a 10 s timeout and
  1.5 MiB read.

## Dev login and deploys

- `DEV_LOGIN` signs you in without GitHub. It only works in debug builds (`src/config.rs`), makes
  the server listen on loopback only (`src/main.rs`), and creates an admin only in an empty
  database (`db::dev_user`). With it on, every sign-in that would need a GitHub token is refused.
- `METRICS_PORT` serves Prometheus metrics (`src/metrics.rs`) without auth, on a port of its
  own that only the cluster reaches; the ingress routes the app port only. They hold counts and
  timings per route pattern (unknown paths are all `unmatched`), no names or links, and reading
  them never touches the database. An unparsable `METRICS_PORT` stops startup.
- CD (`.github/workflows/cd.yml`) runs on pushes to `master` and manual dispatch, never on pull
  requests. `KUBE_CONFIG` lives in the `production` environment, which the repo settings limit
  to `master`. Third-party actions in the deploy job are pinned to commits. The kubeconfig is
  written only after the image is built and pushed, and removed afterwards. CI on pull requests
  runs with `contents: read` and no secrets.

## Where to start reading

1. `src/main.rs`: routes, the `PUBLIC` list, `guard`.
2. `src/auth.rs`: sign-in, sessions, role extractors.
3. `src/github.rs` and `src/github/write.rs`: `request`, `Auth`, and every write.
4. `src/prs/close_pr.rs` and `src/prs/section_pr/open.rs`: `close` and `open`, the only callers
   of those writes.
5. `src/links/fetch.rs` and `src/twir/git.rs`: where outside content comes in.
6. `src/store/credit.rs`: the SQL that decides credit.

## Reporting a vulnerability

Please use GitHub's private vulnerability reporting on this repository: **Security → Report a
vulnerability**. Don't open a public issue.
