#!/usr/bin/env python3
"""Release helpers. See RELEASING.md.

    release.py prepare VERSION  set the workspace version, refresh Cargo.lock and
                                move the changelog's Unreleased notes under VERSION
    release.py check TAG        fail unless TAG is vVERSION for the workspace version
                                and the changelog has a VERSION section; print
                                version= and prerelease= lines for GITHUB_OUTPUT
    release.py notes VERSION    print the changelog section for VERSION
    release.py current          print version= and prerelease= lines for the
                                workspace version, without checking a tag
    release.py --self-test      run the built-in tests and exit

Standard library only, Python 3.9 or later.
"""

import datetime
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CARGO_TOML = os.path.join(ROOT, "Cargo.toml")
CHANGELOG = os.path.join(ROOT, "CHANGELOG.md")

# MAJOR.MINOR.PATCH with an optional pre-release such as -rc.1. No build
# metadata: Docker tags and GitHub release names cannot carry a "+".
VERSION = re.compile(
    r"(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(?:-((?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*))?"
)
UNRELEASED = "## Unreleased"
SECTION = re.compile(r"^## (\S+)(?: - \d{4}-\d{2}-\d{2})?[ \t]*$", re.MULTILINE)


class ReleaseError(Exception):
    pass


def parse_version(text):
    if not VERSION.fullmatch(text or ""):
        raise ReleaseError(f"not a release version (MAJOR.MINOR.PATCH[-pre]): {text!r}")
    return text


def is_prerelease(version):
    return "-" in version


def workspace_version(cargo_toml):
    """The version in Cargo.toml's [workspace.package] table."""
    table = re.search(r"^\[workspace\.package\][ \t]*\n(.*?)(?=^\[|\Z)", cargo_toml, re.MULTILINE | re.DOTALL)
    if not table:
        raise ReleaseError("Cargo.toml has no [workspace.package] table")
    found = re.findall(r'^version[ \t]*=[ \t]*"([^"]*)"[ \t]*$', table.group(1), re.MULTILINE)
    if len(found) != 1:
        raise ReleaseError("[workspace.package] must set version exactly once")
    return found[0]


def set_workspace_version(cargo_toml, version):
    old = workspace_version(cargo_toml)
    table = re.search(r"^\[workspace\.package\][ \t]*\n(.*?)(?=^\[|\Z)", cargo_toml, re.MULTILINE | re.DOTALL)
    body = re.sub(
        r'^(version[ \t]*=[ \t]*)"' + re.escape(old) + '"',
        lambda m: m.group(1) + '"' + version + '"',
        table.group(1),
        count=1,
        flags=re.MULTILINE,
    )
    return cargo_toml[: table.start(1)] + body + cargo_toml[table.end(1):]


def sections(changelog):
    """[(heading name, start of heading, start of body, end of body)]"""
    found = list(SECTION.finditer(changelog))
    return [
        (m.group(1), m.start(), m.end(), found[i + 1].start() if i + 1 < len(found) else len(changelog))
        for i, m in enumerate(found)
    ]


def release_notes(changelog, version):
    for name, _, body, end in sections(changelog):
        if name == version:
            notes = changelog[body:end].strip()
            if not notes:
                raise ReleaseError(f"CHANGELOG.md section {version} is empty")
            return notes + "\n"
    raise ReleaseError(f"CHANGELOG.md has no section for {version}")


def roll_changelog(changelog, version, today):
    """Move the Unreleased notes under a new VERSION heading."""
    found = sections(changelog)
    if any(name == version for name, *_ in found):
        raise ReleaseError(f"CHANGELOG.md already has a section for {version}")
    unreleased = [s for s in found if s[0] == "Unreleased"]
    if len(unreleased) != 1:
        raise ReleaseError(f"CHANGELOG.md needs exactly one '{UNRELEASED}' section")
    _, start, body, end = unreleased[0]
    if not changelog[body:end].strip():
        raise ReleaseError("the Unreleased section is empty; describe the release first")
    heading = f"{UNRELEASED}\n\n## {version} - {today}"
    return changelog[:start] + heading + changelog[body:]


def check(tag, cargo_toml, changelog):
    if not tag.startswith("v"):
        raise ReleaseError(f"release tags look like v1.2.3, not {tag!r}")
    version = parse_version(tag[1:])
    declared = workspace_version(cargo_toml)
    if declared != version:
        raise ReleaseError(f"tag {tag} does not match the workspace version {declared} in Cargo.toml")
    release_notes(changelog, version)
    return version


def read(path):
    with open(path, encoding="utf-8") as stream:
        return stream.read()


def write(path, text):
    with open(path, "w", encoding="utf-8", newline="\n") as stream:
        stream.write(text)


def prepare(version, root=ROOT, run=subprocess.run, today=None, put=write):
    """Bump the version, refresh Cargo.lock and roll the changelog, or change nothing."""
    version = parse_version(version)
    cargo_path, changelog_path = os.path.join(root, "Cargo.toml"), os.path.join(root, "CHANGELOG.md")
    lock_path = os.path.join(root, "Cargo.lock")
    cargo_toml, changelog = read(cargo_path), read(changelog_path)
    lock = read(lock_path) if os.path.exists(lock_path) else None
    if workspace_version(cargo_toml) == version:
        raise ReleaseError(f"the workspace version is already {version}")
    new_changelog = roll_changelog(changelog, version, today or datetime.date.today().isoformat())
    try:
        put(cargo_path, set_workspace_version(cargo_toml, version))
        # Rewrites only the workspace members' versions in the lock file.
        run(["cargo", "update", "--workspace"], cwd=root, check=True)
        put(changelog_path, new_changelog)
    except BaseException:
        # Put everything back, so the same command can simply be run again.
        # Each file is restored even if another cannot be.
        originals = [(cargo_path, cargo_toml), (changelog_path, changelog)]
        if lock is not None:
            originals.append((lock_path, lock))
        stuck = []
        for path, text in originals:
            try:
                try:
                    unchanged = read(path) == text
                except Exception:  # a half-written file may not even decode
                    unchanged = False
                if not unchanged:
                    put(path, text)
            except Exception:
                stuck.append(os.path.basename(path))
        if stuck:
            print(f"error: could not restore {', '.join(stuck)}; check them before retrying", file=sys.stderr)
        raise


def self_test():
    for good in ("0.1.0", "1.2.3", "10.0.0-rc.1", "1.0.0-alpha.beta.2", "1.0.0-0a"):
        assert parse_version(good) == good, good
    for bad in ("1.2", "01.2.3", "1.2.3+build", "v1.2.3", "1.2.3-", "1.2.3-01", ""):
        try:
            parse_version(bad)
        except ReleaseError:
            pass
        else:
            raise AssertionError(f"accepted {bad!r}")
    assert is_prerelease("1.0.0-rc.1") and not is_prerelease("1.0.0")

    toml = '[workspace]\nmembers = ["crates/*"]\n\n[workspace.package]\nversion = "0.0.0"\nedition = "2024"\n\n[workspace.dependencies]\nfoo = { version = "1.0.0" }\n'
    assert workspace_version(toml) == "0.0.0"
    bumped = set_workspace_version(toml, "0.1.0")
    assert workspace_version(bumped) == "0.1.0"
    assert 'foo = { version = "1.0.0" }' in bumped and bumped.count("0.1.0") == 1
    try:
        workspace_version("[package]\nversion = \"1.0.0\"\n")
    except ReleaseError:
        pass
    else:
        raise AssertionError("accepted a manifest without [workspace.package]")

    log = "# Changelog\n\nIntro.\n\n## Unreleased\n\n### Added\n\n- New thing.\n\n## 0.1.0 - 2026-01-02\n\n- First.\n"
    rolled = roll_changelog(log, "0.2.0", "2026-03-04")
    assert "## Unreleased\n\n## 0.2.0 - 2026-03-04\n\n### Added\n\n- New thing." in rolled
    assert release_notes(rolled, "0.2.0") == "### Added\n\n- New thing.\n"
    assert release_notes(rolled, "0.1.0") == "- First.\n"
    for broken, version in (
        (log, "0.1.0"),  # section exists
        ("# Changelog\n\n## Unreleased\n\n## 0.1.0 - 2026-01-02\n\n- First.\n", "0.2.0"),  # nothing to release
        ("# Changelog\n\n## 0.1.0 - 2026-01-02\n\n- First.\n", "0.2.0"),  # no Unreleased
    ):
        try:
            roll_changelog(broken, version, "2026-03-04")
        except ReleaseError:
            pass
        else:
            raise AssertionError("rolled a changelog that should be refused")

    # prepare changes all three files or, when cargo fails, none of them.
    import tempfile

    with tempfile.TemporaryDirectory() as root:
        files = {"Cargo.toml": toml, "CHANGELOG.md": log.replace("0.1.0", "0.0.9"), "Cargo.lock": "lock v0\n"}
        for name, text in files.items():
            write(os.path.join(root, name), text)

        def failing(*args, **kwargs):
            write(os.path.join(root, "Cargo.lock"), "half written\n")
            raise subprocess.CalledProcessError(101, args[0])

        try:
            prepare("0.1.0", root, failing, "2026-03-04")
        except subprocess.CalledProcessError:
            pass
        else:
            raise AssertionError("prepare hid a cargo failure")
        for name, text in files.items():
            assert read(os.path.join(root, name)) == text, f"{name} changed after a failed prepare"

        # A changelog that cannot be written at all undoes the version bump
        # and the lock file too.
        def refusing_changelog(path, text):
            if path.endswith("CHANGELOG.md"):
                raise OSError("read-only")
            write(path, text)

        def bumping(*args, **kwargs):
            write(os.path.join(root, "Cargo.lock"), "lock v1\n")

        try:
            prepare("0.1.0", root, bumping, "2026-03-04", refusing_changelog)
        except OSError:
            pass
        else:
            raise AssertionError("prepare hid a changelog write failure")
        for name, text in files.items():
            assert read(os.path.join(root, name)) == text, f"{name} changed after a failed changelog write"

        # A write that dies halfway through a character still lets the other
        # files be restored, and the original error is the one raised.
        torn = []

        def tearing_changelog(path, text):
            if path.endswith("CHANGELOG.md") and not torn:
                torn.append(path)
                with open(path, "wb") as stream:
                    stream.write("\u00e9".encode("utf-8")[:1])
                raise OSError("disk full")
            write(path, text)

        try:
            prepare("0.1.0", root, bumping, "2026-03-04", tearing_changelog)
        except OSError as error:
            assert str(error) == "disk full", error
        else:
            raise AssertionError("prepare hid a torn changelog write")
        for name, text in files.items():
            assert read(os.path.join(root, name)) == text, f"{name} changed after a torn changelog write"

        def succeeding(*args, **kwargs):
            write(os.path.join(root, "Cargo.lock"), "lock v1\n")

        prepare("0.1.0", root, succeeding, "2026-03-04")
        assert workspace_version(read(os.path.join(root, "Cargo.toml"))) == "0.1.0"
        assert read(os.path.join(root, "Cargo.lock")) == "lock v1\n"
        assert "## 0.1.0 - 2026-03-04" in read(os.path.join(root, "CHANGELOG.md"))

    released = set_workspace_version(toml, "0.2.0")
    assert check("v0.2.0", released, rolled) == "0.2.0"
    for tag in ("0.2.0", "v0.3.0", "v0.2", "v0.2.0+x"):
        try:
            check(tag, released, rolled)
        except ReleaseError:
            pass
        else:
            raise AssertionError(f"accepted tag {tag!r}")
    try:
        check("v0.2.0", released, log)  # no changelog section yet
    except ReleaseError:
        pass
    else:
        raise AssertionError("accepted a release without notes")


def main(argv):
    if argv[1:] == ["--self-test"]:
        self_test()
        print("PASS: release self-test")
        return 0
    if argv[1:] == ["current"]:
        argv = argv + ["-"]
    if len(argv) != 3 or argv[1] not in ("prepare", "check", "notes", "current"):
        print(__doc__)
        return 2
    command, arg = argv[1], argv[2]
    try:
        if command == "current":
            version = workspace_version(read(CARGO_TOML))
            print(f"version={version}")
            print(f"prerelease={'true' if is_prerelease(version) else 'false'}")
        elif command == "prepare":
            prepare(arg)
            print(f"Prepared {arg}. Review the diff, then open a pull request (see RELEASING.md).")
        elif command == "check":
            version = check(arg, read(CARGO_TOML), read(CHANGELOG))
            print(f"version={version}")
            print(f"prerelease={'true' if is_prerelease(version) else 'false'}")
        else:
            sys.stdout.write(release_notes(read(CHANGELOG), parse_version(arg)))
    except ReleaseError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
