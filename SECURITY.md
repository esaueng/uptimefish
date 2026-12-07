# Security policy

## Reporting a vulnerability

Please do not report security vulnerabilities in public issues, pull requests
or discussions.

Report them privately through GitHub's
[private vulnerability reporting](https://github.com/esaueng/uptimeworker/security/advisories/new)
("Report a vulnerability" on the repository's Security tab). Include:

- the affected version or commit,
- the configuration needed to reproduce it, if any,
- steps to reproduce, or a proof of concept, and
- the impact you expect.

We aim to acknowledge a report within three working days and to agree on a
fix and a disclosure date with you. We will credit you in the advisory unless
you ask us not to.

## Supported versions

UptimeWorker has not reached 1.0. Security fixes go into `main` and the next
release; older releases are not patched. Run the latest release.

## Scope

In scope: the `uptimeworker` binary and container image, the REST API, the
dashboard and status pages, and the deployment files in `deploy/`.

Things that are expected behaviour, not vulnerabilities:

- Checks reaching private or loopback addresses when the address policy
  allows them. Self-hosted installs allow them by default; see
  [Which addresses checks may reach](deploy/README.md#which-addresses-checks-may-reach).
- Anyone who can reach a fresh install claiming the owner account before
  first-run setup is done. The deployment guide explains how to keep the
  server private until then.
