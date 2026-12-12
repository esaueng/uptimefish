# Contributing

Thanks for helping with Uptime Fish. Bug reports, fixes, documentation and
new features are all welcome. For anything larger than a small fix, open an
issue first so we can agree on the approach before you spend time on it.

Report security vulnerabilities privately as described in
[SECURITY.md](SECURITY.md), never in a public issue. Everyone taking part is
expected to follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Building and testing

You need `rustup`; it installs the toolchain pinned in `rust-toolchain.toml`
on first use. Nothing else is required for the SQLite build and tests.

CI runs these, and a pull request must pass all of them:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Every pull request must also pass the `cargo-audit` check, which runs
`cargo audit` on `Cargo.lock`. It fails on any dependency with a known
vulnerability, including one published after the dependency reached `main`.
Update the dependency, or, if the advisory cannot affect Uptime Fish, add it
to `.cargo/audit.toml` with the reason.

### Postgres tests

The storage tests always run against SQLite. Set
`UPTIMEFISH_TEST_POSTGRES_URL` to run them against Postgres as well; each
run uses a fresh schema. For example:

```sh
docker run -d --name uw-pg -p 127.0.0.1:5432:5432 \
  -e POSTGRES_USER=uwtest -e POSTGRES_PASSWORD=uwtest -e POSTGRES_DB=uwtest \
  postgres:18-alpine
UPTIMEFISH_TEST_POSTGRES_URL=postgres://uwtest:uwtest@localhost:5432/uwtest \
  cargo test -p uptimefish-storage --locked
```

### Working on the web UI

The dashboard is server-rendered: Askama templates in
`crates/web/templates`, with vendored htmx and uPlot in `crates/web/assets`.
There is no JavaScript build step. To see it with made-up data:

```sh
cargo run -p uptimefish-web --example demo -- 4100
```

Then open <http://localhost:4100> and log in as `demo@acme.test` with the
password `demo-password`. The public status page is at `/status/acme`.

### Benchmark

`crates/bench` measures how many checks a machine sustains against a mock
target. Its options are documented at the top of `crates/bench/src/main.rs`:

```sh
cargo run --release -p uptimefish-bench -- run --monitors 1000 --duration 60
```

Include before and after numbers when a change targets the checker's or the
engine's performance.

### Docker image

```sh
docker buildx build -f deploy/Dockerfile -t uptimefish .
```

## Pull requests

- Keep each pull request to one change, with tests for new behaviour and a
  regression test for every bug fix.
- Update the documentation the change affects: `README.md`,
  `deploy/README.md`, `deploy/config.example.toml`, `crates/api/API.md` or
  `crates/notify/README.md`.
- Add a line under **Unreleased** in `CHANGELOG.md` for every user-visible
  change, under **Breaking** when existing configurations, API clients or
  databases need changes.
- Database changes need a migration in both
  `crates/storage/migrations/sqlite` and `crates/storage/migrations/postgres`.
  Never edit a migration that has been merged.
- Commit subjects follow the existing style: the area, a colon and a short
  imperative summary, such as `checker: cache DNS lookups of check targets`.

## Sign your commits (DCO)

Every commit needs a `Signed-off-by` trailer whose email matches the commit
author, certifying the [Developer Certificate of Origin](https://developercertificate.org/):

```sh
git commit -s
```

To fix the last commit, run `git commit --amend -s --no-edit`. For a whole
branch, run `git rebase --signoff main`. The `dco` check enforces this on
every pull request. There is no CLA.

## Public identity

Commit with your public GitHub name and your GitHub noreply address
(`<id>+<login>@users.noreply.github.com`) if you want to keep your email
private. The `commit-privacy` check rejects private identities on protected
accounts.

## Pull requests from forks

The `dco` and `commit-privacy` checks that `main` requires are posted by the
org's privacy GitHub App from a workflow on `main`; nothing from your branch is
run.
For a pull request from a fork, a maintainer reviews its head commit and runs
**Commit checks (App)** from `main` with that pull request number and the full
head SHA:

```sh
gh workflow run commit-checks-app.yml --ref main -f audit_pr=<number> -f audit_head=<full head SHA>
```

Each new push to the pull request needs a new run.

No machine user, bot account or user-to-server App token may hold
`Actions: write` on this repository: a `workflow_dispatch` attributed to a user
counts as a maintainer's exact-head approval.

## Licence

By contributing, you agree that your contributions are licensed under the
[Apache License, Version 2.0](LICENSE).
