#!/usr/bin/env python3
"""Commit checks for pull requests and pushes.

    commit_checks.py privacy     protected accounts commit only with a public identity
    commit_checks.py dco         every commit carries a matching Signed-off-by line
    commit_checks.py publish     run both checks on a pull request and post them as
                                 the `dco` and `commit-privacy` check runs on its head
    commit_checks.py --self-test run the built-in tests and exit

Commit metadata comes from the GitHub REST API. Nothing from the change under test
is checked out or run. Output names commits by short SHA only and never echoes
names, email addresses or commit messages.

`publish` reads with GH_READ_TOKEN and writes check runs with GH_TOKEN, a GitHub
App token limited to checks: write. It accepts a pull_request_target event for a
pull request from this repository, or a workflow_dispatch naming a pull request
and the exact head commit a maintainer reviewed (for forks).
"""

import contextlib
import io
import json
import os
import re
import subprocess
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request

# Public GitHub logins whose commits must use a public identity: the login itself
# or one of the listed public display names, with that login's noreply address.
PROTECTED = {"petertoday": {"Peter"}}

NOREPLY = re.compile(r"(?:\d+\+)?([A-Za-z0-9-]+(?:\[bot\])?)@users\.noreply\.github\.com", re.IGNORECASE)
SIGNOFF = re.compile(r"^Signed-off-by:[ \t]*(.*?)[ \t]*<([^<>\s]+)>[ \t]*$", re.MULTILINE)
SHA = re.compile(r"[0-9a-f]{40}")
PR_NUMBER = re.compile(r"[1-9][0-9]{0,9}")
ZERO = "0" * 40
WEB_FLOW = ("GitHub", "noreply@github.com")


class CheckError(Exception):
    """A failure whose message is safe to print."""


def _protected():
    return {login.casefold(): {login.casefold()} | {n.casefold() for n in names} for login, names in PROTECTED.items()}


def noreply_login(email):
    match = NOREPLY.fullmatch(email or "")
    return match.group(1).casefold() if match else None


def privacy_problems(commit, actor=""):
    """Messages for each author/committer field that exposes a protected account.

    `actor` is the login that pushed or opened the change. A commit identity that
    GitHub links to no account is treated as the actor's, so a protected account
    committing with an unlinked private email is still caught. Commits GitHub
    itself created (squash and merge commits: web-flow committer with a verified
    GitHub signature) keep their authors' identities and are not attributed to
    the actor.
    """
    protected = _protected()
    committer = commit["commit"]["committer"]
    verified = (commit["commit"].get("verification") or {}).get("verified") is True
    made_by_github = verified and (committer.get("name"), committer.get("email")) == WEB_FLOW
    problems = []
    for field in ("author", "committer"):
        raw = commit["commit"][field]
        name, email = raw.get("name") or "", raw.get("email") or ""
        if field == "committer" and (name, email) == WEB_FLOW:
            continue
        linked = ((commit.get(field) or {}).get("login") or "").casefold()
        email_login = noreply_login(email)
        claimed = {linked, email_login, name.casefold()}
        if not linked and not made_by_github:
            claimed.add(actor.casefold())
        if not claimed & protected.keys():
            continue
        public = (
            email_login in protected
            and linked in ("", email_login)
            and name.casefold() in protected[email_login]
        )
        if not public:
            problems.append(f"has a non-public {field} identity; use your public name and GitHub noreply email")
    return problems


def trailers(message):
    """Trailer lines exactly as `git interpret-trailers --parse` reads them.

    Git itself parses the message text, so wrapped trailers, the 25% rule and
    Git-generated lines behave as in Git. Only the message is passed in; nothing
    is run from the change. System, global and repository config and inherited
    GIT_* variables are ignored. `--no-divider` stops a "---" line in the message
    from being taken for a patch divider. Output is split on "\n" only, the
    boundary Git uses, so Unicode line separators inside a value stay inside it.
    """
    # CRLF line endings become LF; a bare CR stays inside its line, as in Git.
    text = (message or "").replace("\r\n", "\n")
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
    with tempfile.TemporaryDirectory() as empty:
        result = subprocess.run(
            ["git", "interpret-trailers", "--parse", "--no-divider"],
            input=text.encode("utf-8", "surrogateescape"),
            capture_output=True, env=env, cwd=empty, check=True, timeout=30,
        )
    # Bytes, not text mode: text mode's universal newlines would turn a CR inside
    # a trailer value into a line break.
    output = result.stdout.decode("utf-8", "surrogateescape")
    return [line for line in output.split("\n") if line]


def dco_problems(commit, actor=""):
    """A message when a commit lacks a sign-off trailer matching its author email."""
    if len(commit.get("parents") or []) > 1:
        return []  # merge commits carry no new authored change
    if ((commit.get("author") or {}).get("login") or "").endswith("[bot]"):
        return []  # dependency bots cannot certify the DCO
    email = (commit["commit"]["author"].get("email") or "").casefold()
    for name, address in SIGNOFF.findall("\n".join(trailers(commit["commit"].get("message")))):
        if name and address.casefold() == email:
            return []
    return ["has no Signed-off-by line matching its author email; amend with `git commit -s`"]


CHECKS = {"privacy": privacy_problems, "dco": dco_problems}
# Check run name -> check. The names are the required contexts on `main`.
APP_CHECKS = {"dco": "dco", "commit-privacy": "privacy"}


def event_actor(event_name, event):
    """The login responsible for the commits: the PR author, else the sender."""
    if event_name in ("pull_request", "pull_request_target"):
        return (event["pull_request"].get("user") or {}).get("login") or ""
    return (event.get("sender") or {}).get("login") or ""


def commit_range(event_name, event, api):
    """(base, head) to check; base None = all history of head; None = nothing to check."""
    if event_name in ("pull_request", "pull_request_target"):
        pr = event["pull_request"]
        return pr["base"]["sha"], pr["head"]["sha"]
    if event_name == "merge_group":
        group = event["merge_group"]
        return group["base_sha"], group["head_sha"]
    if event_name == "push":
        if event.get("deleted"):
            return None
        base, head = event["before"], event["after"]
        if base == ZERO:
            default = event["repository"]["default_branch"]
            if event.get("ref") == "refs/heads/" + default:
                return None, head  # first push of the default branch
            base = api("/commits/" + urllib.parse.quote(default, safe=""))["sha"]
        return base, head
    raise CheckError("Unsupported event; cannot choose commits to check.")


def collect(base, head, api):
    if not SHA.fullmatch(head) or (base is not None and not SHA.fullmatch(base)):
        raise CheckError("Invalid commit range.")
    if base == head:
        return []
    commits = []
    page = 1
    if base is None:
        while True:
            batch = api(f"/commits?sha={head}&per_page=100&page={page}")
            commits.extend(batch)
            if len(batch) < 100:
                return commits
            page += 1
    total = None
    while True:
        result = api(f"/compare/{base}...{head}?per_page=100&page={page}")
        if total is None:
            total = result["total_commits"]
        elif total != result["total_commits"]:
            raise CheckError("Commit range changed while checking it.")
        commits.extend(result["commits"])
        if len(commits) >= total:
            break
        if not result["commits"]:
            raise CheckError("Incomplete commit range.")
        page += 1
    if len(commits) != total or len({c["sha"] for c in commits}) != total:
        raise CheckError("Incomplete or duplicate commit range.")
    return commits


def approved_pull_request(event_name, event, read):
    """The pull request whose head the App may judge, or CheckError.

    A pull_request_target event qualifies only for a branch of this repository
    into the default branch. Any other head (a fork) needs a maintainer to review
    it and dispatch the workflow with the PR number and that exact head SHA; the
    dispatch is refused once the head moves on.
    """
    repository = event["repository"]
    if event_name == "pull_request_target":
        pr = event["pull_request"]
        head_repo = pr["head"].get("repo") or {}
        if head_repo.get("id") != repository["id"]:
            raise CheckError("A pull request from a fork needs a maintainer to review its head and "
                             "dispatch this workflow with audit_pr and audit_head.")
    elif event_name == "workflow_dispatch":
        # Approval is a person's act: a token held by automation (a bot, an App or
        # another workflow with actions: write) must not approve a head.
        # No machine user, bot account or user-to-server App token may hold
        # Actions: write on this repository: a user-attributed dispatch counts as
        # a maintainer's exact-head approval (see CONTRIBUTING.md).
        sender = event.get("sender") or {}
        if sender.get("type") != "User" or str(sender.get("login", "")).endswith("[bot]"):
            raise CheckError("Only a maintainer's own dispatch can approve a pull request head.")
        inputs = event.get("inputs") or {}
        number, head = str(inputs.get("audit_pr", "")), str(inputs.get("audit_head", ""))
        if not PR_NUMBER.fullmatch(number) or not SHA.fullmatch(head):
            raise CheckError("Dispatch needs audit_pr (a PR number) and audit_head (a full commit SHA).")
        pr = read("/pulls/" + number)
        if pr["state"] != "open" or pr["head"]["sha"] != head:
            raise CheckError("The pull request is closed or its head is not the approved commit.")
    else:
        raise CheckError("Unsupported event; check runs are not published.")
    if pr["base"]["ref"] != repository["default_branch"]:
        raise CheckError("Only pull requests into the default branch are checked.")
    if not SHA.fullmatch(pr["head"]["sha"]) or not SHA.fullmatch(pr["base"]["sha"]):
        raise CheckError("Invalid commit range.")
    return pr


def publish(pr, read, write, details_url):
    """Post each App check on the PR head; success only when it found no problems."""
    head, base = pr["head"]["sha"], pr["base"]["sha"]
    actor = (pr.get("user") or {}).get("login") or ""
    runs = {}
    results = {}
    try:
        for name in APP_CHECKS:
            runs[name] = write("POST", "/check-runs", {
                "name": name, "head_sha": head, "status": "in_progress", "details_url": details_url,
            })["id"]
        commits = collect(base, head, read)
        for name, check in APP_CHECKS.items():
            results[name] = [f"Commit {c['sha'][:12]} {p}." for c in commits for p in CHECKS[check](c, actor)]
            for line in results[name]:
                print(f"::error::{name}: {line}")
        print(f"Checked {len(commits)} commits at {head[:12]}.")
    finally:
        failed_update = False
        for name, run_id in runs.items():
            problems = results.get(name)
            if problems is None:
                title, summary = "Not checked", "The check could not finish; re-run it. See the workflow log."
            elif problems:
                title, summary = f"{len(problems)} problems", "\n".join(f"- {p}" for p in problems)
            else:
                title, summary = "Passed", f"Checked the pull request's commits up to {head[:12]}."
            try:
                write("PATCH", f"/check-runs/{run_id}", {
                    "status": "completed",
                    "conclusion": "success" if problems == [] else "failure",
                    "output": {"title": title, "summary": summary[:60000]},
                })
            except CheckError:
                failed_update = True
        if failed_update:
            raise CheckError("A check run could not be completed; re-run the workflow.")
    return 1 if any(results.values()) else 0


def github_api(token, base_url, repository):
    """read(path) for GETs; read.send(method, path, payload) for writes."""
    def request(path):
        return send("GET", path, None)

    def send(method, path, payload):
        req = urllib.request.Request(
            f"{base_url.rstrip('/')}/repos/{repository}{path}",
            method=method,
            data=None if payload is None else json.dumps(payload).encode("utf-8"),
            headers={
                "Authorization": "Bearer " + token,
                "Accept": "application/vnd.github+json",
                "X-GitHub-Api-Version": "2022-11-28",
                "Content-Type": "application/json",
            },
        )
        try:
            with urllib.request.urlopen(req, timeout=30) as response:
                return json.load(response)
        except (urllib.error.URLError, ValueError):
            raise CheckError(f"GitHub API {method} failed; re-run the check.") from None

    request.send = send
    return request


def self_test():
    # Synthetic identities only.
    login = next(iter(PROTECTED))
    display = next(iter(PROTECTED[login]), login)

    def commit(name, email, linked=None, message="", parents=1):
        raw = {"name": name, "email": email}
        account = {"login": linked} if linked else None
        return {
            "sha": "a" * 40,
            "commit": {"author": raw, "committer": raw, "message": message},
            "author": account,
            "committer": account,
            "parents": [{}] * parents,
        }

    noreply = f"123+{login}@users.noreply.github.com"
    assert privacy_problems(commit(login, noreply, login)) == []
    assert privacy_problems(commit(display, noreply, login)) == []
    assert privacy_problems(commit(display, f"{login}@users.noreply.github.com")) == []
    assert len(privacy_problems(commit(display, "someone@example.invalid", login))) == 2
    assert len(privacy_problems(commit(login, "someone@example.invalid"))) == 2
    assert len(privacy_problems(commit("Real Name", noreply, login))) == 2
    assert len(privacy_problems(commit(login, "other@users.noreply.github.com", login))) == 2
    assert privacy_problems(commit("Contributor", "c@example.invalid", "contributor")) == []
    web = commit(display, noreply, login)
    web["commit"]["committer"] = {"name": "GitHub", "email": "noreply@github.com"}
    web["committer"] = None
    assert privacy_problems(web) == []
    # The web-flow identity is accepted only as committer.
    spoof = commit(display, noreply, login)
    spoof["commit"]["author"] = {"name": "GitHub", "email": "noreply@github.com"}
    spoof["author"] = None
    assert privacy_problems(spoof, login) == ["has a non-public author identity; use your public name and GitHub noreply email"]
    # An unlinked private identity is attributed to the protected actor.
    assert len(privacy_problems(commit("Real Name", "private@example.invalid"), login)) == 2
    assert privacy_problems(commit("Real Name", "private@example.invalid"), "contributor") == []
    assert privacy_problems(commit("Contributor", "c@example.invalid", "contributor"), login) == []
    assert privacy_problems(commit(display, noreply), login) == []
    # A squash or merge made by GitHub keeps an unlinked contributor author.
    squash = commit("Contributor", "c@example.invalid")
    squash["commit"]["committer"] = {"name": "GitHub", "email": "noreply@github.com"}
    squash["commit"]["verification"] = {"verified": True}
    assert privacy_problems(squash, login) == []
    # Without GitHub's verified signature, web-flow committer metadata proves nothing.
    forged = commit("Real Name", "private@example.invalid")
    forged["commit"]["committer"] = {"name": "GitHub", "email": "noreply@github.com"}
    forged["commit"]["verification"] = {"verified": False}
    assert len(privacy_problems(forged, login)) == 1

    signed = "Fix\n\nSigned-off-by: Example Dev <dev@example.invalid>\n"
    assert dco_problems(commit("Example Dev", "dev@example.invalid", message=signed)) == []
    assert dco_problems(commit("Example Dev", "DEV@example.invalid", message=signed)) == []
    assert len(dco_problems(commit("Example Dev", "other@example.invalid", message=signed))) == 1
    assert len(dco_problems(commit("Example Dev", "dev@example.invalid", message="Fix"))) == 1
    assert len(dco_problems(commit("E", "dev@example.invalid", message="x\nSigned-off-by: <dev@example.invalid>"))) == 1
    assert dco_problems(commit("Example Dev", "dev@example.invalid", message="Merge", parents=2)) == []
    assert dco_problems(commit("dependabot[bot]", "bot@example.invalid", "dependabot[bot]")) == []
    # A sign-off quoted in the body, not in the trailer block, does not count.
    quoted = "Fix\n\nSigned-off-by: Example Dev <dev@example.invalid>\n\nMore notes.\n"
    assert len(dco_problems(commit("Example Dev", "dev@example.invalid", message=quoted))) == 1
    subject_only = "Signed-off-by: Example Dev <dev@example.invalid>"
    assert len(dco_problems(commit("Example Dev", "dev@example.invalid", message=subject_only))) == 1
    with_coauthor = "Fix\n\nBody.\n\nCo-Authored-By: Bot <b@example.invalid>\nSigned-off-by: Example Dev <dev@example.invalid>\n"
    assert dco_problems(commit("Example Dev", "dev@example.invalid", message=with_coauthor)) == []
    # Git's 25% rule: a sign-off closing a paragraph of prose is not a trailer.
    prose = "Fix\n\nOne.\nTwo.\nThree.\nFour.\nSigned-off-by: Example Dev <dev@example.invalid>\n"
    assert len(dco_problems(commit("Example Dev", "dev@example.invalid", message=prose))) == 1
    short = "Fix\n\nNote.\nSigned-off-by: Example Dev <dev@example.invalid>\n"
    assert dco_problems(commit("Example Dev", "dev@example.invalid", message=short)) == []
    crlf = with_coauthor.replace("\n", "\r\n")
    assert dco_problems(commit("Example Dev", "dev@example.invalid", message=crlf)) == []
    # Cases where an approximate parser diverged from Git.
    after_prose = "Fix\n\nSigned-off-by: Example Dev <dev@example.invalid>\nProse.\n  one\n  two\n  three\n"
    assert len(dco_problems(commit("Example Dev", "dev@example.invalid", message=after_prose))) == 1
    folded = "Fix\n\nSigned-off-by: Example Dev\n <dev@example.invalid>\n"
    assert dco_problems(commit("Example Dev", "dev@example.invalid", message=folded)) == []
    cherry = "Fix\n\nOne.\nTwo.\nThree.\nSigned-off-by: Example Dev <dev@example.invalid>\n(cherry picked from commit " + "c" * 40 + ")\n"
    assert dco_problems(commit("Example Dev", "dev@example.invalid", message=cherry)) == []
    notes = "Fix\n\n--- Notes ---\nDetails.\n\nSigned-off-by: Example Dev <dev@example.invalid>\n"
    assert dco_problems(commit("Example Dev", "dev@example.invalid", message=notes)) == []
    hidden = "Fix\n\nReviewed-by: A\u2028Signed-off-by: Example Dev <dev@example.invalid>\n"
    assert len(dco_problems(commit("Example Dev", "dev@example.invalid", message=hidden))) == 1
    bare_cr = "Fix\n\nReviewed-by: A\rSigned-off-by: Example Dev <dev@example.invalid>\n"
    assert len(dco_problems(commit("Example Dev", "dev@example.invalid", message=bare_cr))) == 1
    wrapped = "Fix\n\nSigned-off-by: Example Dev <dev@example.invalid>\nReviewed-by: A Reviewer\n  <r@example.invalid>\n"
    assert dco_problems(commit("Example Dev", "dev@example.invalid", message=wrapped)) == []

    pr = {"pull_request": {"base": {"sha": "a" * 40}, "head": {"sha": "b" * 40}}}
    assert commit_range("pull_request_target", pr, None) == ("a" * 40, "b" * 40)
    assert event_actor("pull_request_target", {"pull_request": {"user": {"login": "x"}}, "sender": {"login": "y"}}) == "x"
    assert event_actor("push", {"sender": {"login": "y"}}) == "y"
    assert commit_range("push", {"deleted": True}, None) is None
    repo = {"default_branch": "main"}
    first = {"before": ZERO, "after": "b" * 40, "ref": "refs/heads/main", "repository": repo}
    assert commit_range("push", first, None) == (None, "b" * 40)
    branch = {"before": ZERO, "after": "b" * 40, "ref": "refs/heads/topic", "repository": repo}
    assert commit_range("push", branch, lambda path: {"sha": "c" * 40}) == ("c" * 40, "b" * 40)

    pages = []

    def compare(path):
        page = int(path.rsplit("=", 1)[1])
        pages.append(page)
        start = (page - 1) * 100
        return {"total_commits": 251, "commits": [{"sha": f"{i:040x}"} for i in range(start, min(start + 100, 251))]}

    assert len(collect("a" * 40, "b" * 40, compare)) == 251 and pages == [1, 2, 3]
    assert collect("a" * 40, "a" * 40, None) == []
    try:
        collect("a" * 40, "b" * 40, lambda path: {"total_commits": 2, "commits": []})
    except CheckError:
        pass
    else:
        raise AssertionError("incomplete range accepted")
    try:
        collect("not-a-sha", "b" * 40, None)
    except CheckError:
        pass
    else:
        raise AssertionError("invalid range accepted")

    _self_test_publish(commit, signed)


def _refused(call):
    try:
        call()
    except CheckError:
        return True
    return False


def _self_test_publish(commit, signed):
    repository = {"id": 7, "default_branch": "main"}

    def pull(head_repo_id=7, base_ref="main", head="b" * 40, state="open"):
        return {
            "number": 5, "state": state, "user": {"login": "contributor"},
            "base": {"ref": base_ref, "sha": "a" * 40},
            "head": {"sha": head, "repo": None if head_repo_id is None else {"id": head_repo_id}},
        }

    def target(pr):
        return {"pull_request": pr, "repository": repository}

    def no_read(path):
        raise AssertionError("unexpected read " + path)

    # Same-repository pull requests into the default branch qualify directly.
    assert approved_pull_request("pull_request_target", target(pull()), no_read)["head"]["sha"] == "b" * 40
    # Forks (or a deleted fork) never get a verdict from the event alone.
    assert _refused(lambda: approved_pull_request("pull_request_target", target(pull(head_repo_id=8)), no_read))
    assert _refused(lambda: approved_pull_request("pull_request_target", target(pull(head_repo_id=None)), no_read))
    assert _refused(lambda: approved_pull_request("pull_request_target", target(pull(base_ref="topic")), no_read))
    for name in ("pull_request", "push", "workflow_run", "merge_group", "schedule"):
        assert _refused(lambda: approved_pull_request(name, target(pull()), no_read))

    # A maintainer approves a fork's exact head by dispatch.
    def dispatch(number, head, sender=None):
        if sender is None:
            sender = {"login": "maintainer", "type": "User"}
        return {"inputs": {"audit_pr": number, "audit_head": head}, "repository": repository, "sender": sender}

    def reads(pr):
        def read(path):
            assert path == "/pulls/5", path
            return pr
        return read

    fork = pull(head_repo_id=8)
    assert approved_pull_request("workflow_dispatch", dispatch("5", "b" * 40), reads(fork)) is fork
    assert _refused(lambda: approved_pull_request("workflow_dispatch", dispatch("5", "c" * 40), reads(fork)))
    assert _refused(lambda: approved_pull_request("workflow_dispatch", dispatch("5", "b" * 40), reads(pull(head_repo_id=8, state="closed"))))
    assert _refused(lambda: approved_pull_request("workflow_dispatch", dispatch("5", "b" * 40), reads(pull(base_ref="topic"))))
    for number, head in (("", "b" * 40), ("05", "b" * 40), ("5/../x", "b" * 40), ("5", "b" * 12), ("5", "B" * 40), ("5", "")):
        assert _refused(lambda: approved_pull_request("workflow_dispatch", dispatch(number, head), no_read))
    assert _refused(lambda: approved_pull_request("workflow_dispatch", {"repository": repository}, no_read))
    # Automation cannot approve, even with a matching head.
    for sender in ({"login": "github-actions[bot]", "type": "Bot"}, {"login": "some-app[bot]", "type": "Bot"},
                   {"login": "x[bot]", "type": "User"}, {"login": "org", "type": "Organization"}, {}):
        assert _refused(lambda: approved_pull_request("workflow_dispatch", dispatch("5", "b" * 40, sender), reads(fork)))
    no_sender = dispatch("5", "b" * 40)
    del no_sender["sender"]
    assert _refused(lambda: approved_pull_request("workflow_dispatch", no_sender, reads(fork)))

    # Publishing posts both required contexts on the PR head, never another SHA.
    def run(commits, fail_write=None):
        posted = []

        def read(path):
            assert path.startswith("/compare/" + "a" * 40 + "..." + "b" * 40), path
            if isinstance(commits, Exception):
                raise commits
            return {"total_commits": len(commits), "commits": commits}

        def write(method, path, payload):
            posted.append((method, path, payload))
            if fail_write == (method, len(posted)):
                raise CheckError("synthetic write failure")
            return {"id": len(posted)}

        # Keep synthetic ::error:: lines out of the real job's annotations.
        with contextlib.redirect_stdout(io.StringIO()):
            try:
                code = publish(pull(), read, write, "https://example.invalid/run")
            except CheckError:
                code = "error"
        return code, posted

    def conclusions(posted):
        created = {i + 1: p["name"] for i, (m, _, p) in enumerate(posted) if m == "POST"}
        return {created[int(path.rsplit("/", 1)[1])]: p["conclusion"] for m, path, p in posted if m == "PATCH"}

    good = commit("Example Dev", "dev@example.invalid", message=signed)
    code, posted = run([good])
    assert code == 0
    creates = [p for m, _, p in posted if m == "POST"]
    assert [c["name"] for c in creates] == ["dco", "commit-privacy"]
    assert all(c["head_sha"] == "b" * 40 and c["status"] == "in_progress" for c in creates)
    assert conclusions(posted) == {"dco": "success", "commit-privacy": "success"}

    unsigned = commit("Example Dev", "dev@example.invalid", message="Fix")
    code, posted = run([unsigned])
    assert code == 1 and conclusions(posted) == {"dco": "failure", "commit-privacy": "success"}
    summary = next(p["output"]["summary"] for m, _, p in posted if m == "PATCH" and p["conclusion"] == "failure")
    assert "dev@example.invalid" not in summary and "a" * 12 in summary

    # An API failure part-way leaves no check pending or passing.
    code, posted = run(CheckError("synthetic read failure"))
    assert code == "error" and conclusions(posted) == {"dco": "failure", "commit-privacy": "failure"}
    code, posted = run([good], fail_write=("POST", 2))
    assert code == "error" and conclusions(posted) == {"dco": "failure"}
    code, posted = run([unsigned], fail_write=("PATCH", 3))
    assert code == "error" and conclusions(posted)["commit-privacy"] == "success"

    # The HTTP adapter sends reads and writes with their own tokens and methods.
    sent = []

    class Response(io.BytesIO):
        def __enter__(self):
            return self

        def __exit__(self, *exc):
            return False

    def urlopen(req, timeout):
        sent.append((req.get_method(), req.full_url, req.get_header("Authorization"), req.data))
        return Response(b'{"id": 9}')

    real_urlopen, urllib.request.urlopen = urllib.request.urlopen, urlopen
    try:
        read = github_api("read-token", "https://api.example.invalid/", "o/r")
        write = github_api("app-token", "https://api.example.invalid", "o/r").send
        assert read("/pulls/5") == {"id": 9}
        assert write("POST", "/check-runs", {"name": "dco"}) == {"id": 9}
    finally:
        urllib.request.urlopen = real_urlopen
    assert sent == [
        ("GET", "https://api.example.invalid/repos/o/r/pulls/5", "Bearer read-token", None),
        ("POST", "https://api.example.invalid/repos/o/r/check-runs", "Bearer app-token", b'{"name": "dco"}'),
    ]


def main_publish(event_name, event):
    base_url, repository = os.environ["GITHUB_API_URL"], os.environ["GITHUB_REPOSITORY"]
    read = github_api(os.environ["GH_READ_TOKEN"], base_url, repository)
    write = github_api(os.environ["GH_TOKEN"], base_url, repository).send
    pr = approved_pull_request(event_name, event, read)
    details = f"{os.environ['GITHUB_SERVER_URL']}/{repository}/actions/runs/{os.environ['GITHUB_RUN_ID']}"
    return publish(pr, read, write, details)


def main(argv):
    if len(argv) != 2 or argv[1] not in (*CHECKS, "publish"):
        print(__doc__)
        return 2
    with open(os.environ["GITHUB_EVENT_PATH"], encoding="utf-8") as stream:
        event = json.load(stream)
    if argv[1] == "publish":
        return main_publish(os.environ["GITHUB_EVENT_NAME"], event)
    api = github_api(os.environ["GH_TOKEN"], os.environ["GITHUB_API_URL"], os.environ["GITHUB_REPOSITORY"])
    selected = commit_range(os.environ["GITHUB_EVENT_NAME"], event, api)
    if selected is None:
        print("Branch deleted: no commits to check.")
        return 0
    commits = collect(*selected, api)
    actor = event_actor(os.environ["GITHUB_EVENT_NAME"], event)
    failures = 0
    for commit in commits:
        for problem in CHECKS[argv[1]](commit, actor):
            print(f"::error::Commit {commit['sha'][:12]} {problem}.")
            failures += 1
    print(f"Checked {len(commits)} commits: {failures} problems.")
    return 1 if failures else 0


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        self_test()  # synthetic data only, so a failure may show its traceback
        print("PASS: commit check self-test")
        sys.exit(0)
    try:
        sys.exit(main(sys.argv))
    except CheckError as error:
        print(f"::error::{error}")
        sys.exit(1)
    except (KeyError, TypeError, OSError, AssertionError):
        print("::error::Commit check failed; details withheld.")
        sys.exit(1)
