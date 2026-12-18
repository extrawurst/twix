_default:
    @just --list

# first-time local setup: .env with dev login, local Postgres, all TWIR issues imported
setup:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ ! -f .env ]; then
      sed "s|^SESSION_KEY=.*|SESSION_KEY=$(openssl rand -base64 64 | tr -d '\n')|" .env.example > .env
      handle=$(gh api user -q .login 2>/dev/null || true)
      [ -n "$handle" ] && sed -i.bak "s|^DEV_LOGIN=.*|DEV_LOGIN=$handle|" .env && rm -f .env.bak
      echo "wrote .env (DEV_LOGIN=$(grep '^DEV_LOGIN=' .env | cut -d= -f2)); edit it if that's not you"
    fi
    just db
    just import

# start the local Postgres from compose.yaml
db:
    docker compose up -d --wait

# wipe the local Postgres; `just import` refills it
db-reset:
    docker compose down -v
    just db

# run the app locally against the database in .env
dev:
    cargo run

# fmt check, clippy, tests: what CI will run
check:
    cargo fmt --check
    cargo clippy --all-targets --locked -- -D warnings
    cargo test --locked

fmt:
    cargo fmt

# build the release image locally, as CD does
docker:
    docker build -t twix:dev .

# run that image against the database in .env (mounted, so dotenvy parses quotes as cargo run does)
docker-run: docker
    docker run --rm -p 3000:8080 -v "$PWD/.env:/.env:ro" -e PORT=8080 twix:dev

# build + deploy master now (CD also runs on every push to master)
deploy:
    gh workflow run cd.yml --ref master
    gh run watch $(gh run list --workflow=cd.yml --limit 1 --json databaseId -q '.[0].databaseId')

# import this-week-in-rust issues into the database in .env; --full re-fetches already imported ones
import *args:
    cargo run -- import {{ args }}

# recompute duplicate-detection keys in place after changing the rules in src/links.rs
rekey:
    cargo run -- rekey

# set a user's role (reader | editor | admin), adding them if needed: just role <handle> <role>
role handle role:
    #!/usr/bin/env bash
    set -euo pipefail
    set -a; source .env; set +a
    # Via stdin: psql doesn't expand :'handle' in -c.
    echo "INSERT INTO users (github_login, role) VALUES (:'handle', :'role') ON CONFLICT (github_login) DO UPDATE SET role = EXCLUDED.role RETURNING github_login, role;" \
      | psql "$DATABASE_URL" -X -v ON_ERROR_STOP=1 -v handle="{{ lowercase(handle) }}" -v role="{{ role }}"

# PR history scan from the CLI with your gh login (the Admin page does the same in the app)
scan-prs *args:
    GITHUB_TOKEN=$(gh auth token) cargo run -- scan-prs {{ args }}

# one sync of open this-week-in-rust PRs into the draft page (the server does this every 10 min)
sync-prs:
    cargo run -- sync-prs

# Store SQL against the local Docker Postgres (rolled back; leaves no data)
test-db: db
    TWIX_TEST_DATABASE_URL="postgres://twix:twix@localhost:5433/twix?sslmode=disable" cargo test --locked db_tests -- --nocapture

# Run twix on a fork with the GitHub App installed, on the local Docker database (real sign-in)
fork-test repo: db
    DATABASE_URL="postgres://twix:twix@localhost:5433/twix?sslmode=disable" DEV_LOGIN= TWIR_REPO={{ repo }} cargo run

# Make a GitHub handle admin in the local Docker database (for fork-test's real sign-in)
fork-admin handle: db
    # Via stdin: psql doesn't expand :'handle' in -c.
    echo "INSERT INTO users (github_login, role) VALUES (lower(:'handle'), 'admin') ON CONFLICT (github_login) DO UPDATE SET role = 'admin', deactivated_at = NULL, deactivated_by = NULL RETURNING github_login, role;" \
      | docker compose exec -T postgres psql -U twix -X -v ON_ERROR_STOP=1 -v handle={{ handle }}

