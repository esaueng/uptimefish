## What and why

<!-- What this changes and the problem it solves. Link the issue, if any. -->

## Checklist

- [ ] `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings` and `cargo test --workspace --locked` pass
- [ ] Tests cover the change; bug fixes include a regression test
- [ ] User-visible changes have a line under **Unreleased** in `CHANGELOG.md`
- [ ] Affected docs are updated (`README.md`, `deploy/`, `crates/api/API.md`, `crates/notify/README.md`)
- [ ] Every commit is signed off (`git commit -s`)
