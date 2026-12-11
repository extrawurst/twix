# twix

Editorial tool for [This Week in Rust](https://this-week-in-rust.org/), live at
[twix.rustunit.com](https://twix.rustunit.com). For now it covers the *Updates from Rust Community*
section; the [repo](https://github.com/rust-lang/this-week-in-rust) is the source of truth.

## How it works

See [How it works](https://twix.rustunit.com/community/guide) in the app (sign-in required):
the weekly flow, what the labels mean, credit rules, data model and infra.
[SECURITY.md](SECURITY.md) covers what twix does with your GitHub account and how to report a vulnerability.

## Stack

Rust (axum, diesel, askama) · Neon Postgres · Docker on k3s, deployed by GitHub Actions on push to `master`.

## Contributing

Needs Rust, Docker and [just](https://github.com/casey/just). No GitHub App or cloud DB:

```sh
just setup    # .env with dev login, local Postgres in Docker, all TWIR issues imported
just dev      # http://localhost:3000, "Sign in" logs you in as DEV_LOGIN (admin)
just check    # what CI runs
```

`just sync-prs` pulls in the open community PRs, `just scan-prs` the PR history (uses your
`gh` login). `just --list` shows the rest.

## Future

* rate submissions through an API: how much AI is in a post
* close community PRs once the update section is generated with the appropriate feedback

## License

MIT, see [LICENSE](LICENSE).
