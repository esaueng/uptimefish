# Releasing

Releases are cut from `main` by pushing a tag. The tag `vX.Y.Z` publishes:

- `uptimefish-X.Y.Z-x86_64-unknown-linux-gnu.tar.gz` and
  `uptimefish-X.Y.Z-aarch64-unknown-linux-gnu.tar.gz`, each holding the
  binary, `LICENSE`, `NOTICE`, `README.md`, `CHANGELOG.md`, the example
  config and the systemd unit, plus `SHA256SUMS`;
- the container image `ghcr.io/esaueng/uptimefish` tagged `X.Y.Z`, `X.Y`
  and `latest`;
- the push agent's image `ghcr.io/esaueng/uptimefish-agent`, tagged the
  same way. The dashboard's install command for an agent names
  `uptimefish-agent:X.Y.Z`, the server's own version;
- a GitHub release whose notes are the `X.Y.Z` section of `CHANGELOG.md`.

GitHub makes a new container package private. After the first release
that publishes `uptimefish-agent`, make that package public once, under
its **Package settings**, or agents cannot pull it.

Once the repository is public, the archives and the images also get signed
build provenance (`gh attestation verify <file> --repo esaueng/uptimefish`).

## Choosing the version

Versions follow [Semantic Versioning](https://semver.org/). Before 1.0, bump
the minor version (0.**x**.0) for breaking changes or new features and the
patch version for fixes. A version with a pre-release suffix, such as
`0.3.0-rc.1`, is published as a GitHub pre-release with only its own image
tag; it never moves `latest` or `X.Y`.

## Steps

1. Make sure `CHANGELOG.md` has every user-visible change under
   **Unreleased**, with breaking changes under **Breaking** and what
   operators must do.

2. On a branch from an up-to-date `main`, run:

   ```sh
   python3 .github/scripts/release.py prepare X.Y.Z
   ```

   It sets the workspace version in `Cargo.toml`, updates `Cargo.lock` and
   moves the **Unreleased** notes under a dated `X.Y.Z` heading.

3. Commit the result as `release: X.Y.Z` (signed off), open a pull request
   and merge it once the checks pass.

4. Tag the merge commit on `main` and push the tag:

   ```sh
   git fetch origin
   git tag -a vX.Y.Z -m "Uptime Fish X.Y.Z" origin/main
   git push origin vX.Y.Z
   ```

5. Watch the **Release** workflow. It refuses a tag that does not match
   `Cargo.toml`, has no changelog section or is not on `main`. It pushes the
   images only after both binaries have built, and creates the GitHub
   release last, once both images are pushed.

## If a release fails

A failure before the `publish` job leaves no GitHub release. A failure inside
it can leave an unpublished draft; delete that draft on the releases page
before re-running, or the run stops. If an image was
already pushed, the next attempt overwrites its tags. Fix the problem on
`main`, then move the tag and push it again:

```sh
git push origin :refs/tags/vX.Y.Z
git tag -f -a vX.Y.Z -m "Uptime Fish X.Y.Z" origin/main
git push origin vX.Y.Z
```

Never move the tag of a published release. Release a new patch version
instead.
