#!/usr/bin/env python3
"""Bump the laravel-rust pin for the automated re-pin pull request.

Usage: python3 -I scripts/repin_bump.py NEW_FRAMEWORK_VERSION [--date YYYY-MM-DD] [--release-url URL]

Run from the repository root. It edits files only; the workflow updates the lockfiles, commits,
pushes and opens the pull request. It prints `key=value` lines for the workflow.

What it changes (UPGRADE.md's re-pin checklist, step 6, the parts a script can do):

- the pin `=OLD` in Cargo.toml, examples/saas/Cargo.toml, the install snippets in README.md and
  docs/guide/, and the departures table in docs/reference/version-pairing.md;
- the package's own version, when the CHANGELOG has nothing unreleased: `0.N.0-beta.M` becomes
  `0.N.0-beta.M+1`, any other version gets its patch number bumped. Cargo.toml, the install
  snippets and docs/.vitepress/config.mts follow it. With unreleased changes waiting, the version
  is left for the release that ships them, and the re-pin is recorded under Unreleased;
- a row in the pairing tables of UPGRADE.md, README.md and docs/reference/version-pairing.md;
- an "Upgrading to" section in UPGRADE.md and a CHANGELOG entry saying no package code changed.

The package's minor version follows the framework's, so only a patch release of the framework
(0.2.0 to 0.2.1) is re-pinned here. A new framework minor (0.2 to 0.3) starts a new package line
at `0.3.0-beta.1` and comes with an upgrade guide to read (the framework's `docs/upgrade.md`): the
script refuses it, and a maintainer re-pins it by hand.

It refuses, changing nothing, when the pin is already NEW, when NEW isn't newer, when NEW is a new
framework minor or major, or when a file doesn't look as expected, so a surprise never becomes a half-edited pull request.
"""

from __future__ import annotations

import argparse
import datetime
import pathlib
import re
import sys

ROOT = pathlib.Path.cwd()
PIN = re.compile(r'version = "=(\d+\.\d+\.\d+)", package = "laravel-rust"')
# `laravel-rust-workflow`, a direct dependency for the workflow store's types, moves with the pin.
WORKFLOW_PIN = re.compile(r'version = "=(\d+\.\d+\.\d+)", package = "laravel-rust-workflow"')
PIN_SNIPPET = re.compile(r'(package = "laravel-rust", version = ")=(\d+\.\d+\.\d+)(")')
PACKAGE_VERSION = re.compile(r'^version = "([^"]+)"$', re.M)
SEMVER = re.compile(r"^\d+\.\d+\.\d+$")


class Refused(Exception):
    """A file isn't as the script expects; nothing is written."""


def parse(version: str) -> tuple[int, int, int]:
    if not SEMVER.match(version):
        raise Refused(f"{version!r} isn't a plain MAJOR.MINOR.PATCH version")
    major, minor, patch = (int(part) for part in version.split("."))
    return major, minor, patch


def next_version(current: str) -> str:
    beta = re.fullmatch(r"(\d+\.\d+\.\d+)-beta\.(\d+)", current)
    if beta:
        return f"{beta.group(1)}-beta.{int(beta.group(2)) + 1}"
    major, minor, patch = parse(current)
    return f"{major}.{minor}.{patch + 1}"


def bump_pin(match: re.Match[str], old: str, new: str) -> str:
    """A pin snippet moved to `new` if it pins `old`; any other (an older line's, say) as it is."""
    if match.group(2) != old:
        return match.group(0)
    return f"{match.group(1)}={new}{match.group(3)}"


def unreleased_body(changelog: str) -> str | None:
    """The text of the `## [Unreleased]` section, or None when there is no such section."""
    match = re.search(r"^## \[Unreleased\]\n(.*?)(?=^## \[)", changelog, re.M | re.S)
    return match.group(1) if match else None


def insert_table_row(text: str, row: str, file: str) -> str:
    """Put `row` first in the version-pairing table (the one whose header names both crates),
    replacing an `Unreleased` row an earlier run left there."""
    header = re.search(
        r"^\| `laravel-rust-tenancy` \| `laravel-rust` \|\n\|---\|---\|\n", text, re.M
    )
    if not header:
        raise Refused(f"{file}: no version-pairing table")
    rest = text[header.end() :]
    if rest.startswith("| Unreleased |"):
        rest = rest.split("\n", 1)[1]
    return text[: header.end()] + row + "\n" + rest


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("framework")
    parser.add_argument("--date", default=datetime.date.today().isoformat())
    parser.add_argument("--release-url", default="")
    args = parser.parse_args()

    new = args.framework
    files: dict[str, str] = {}

    def read(name: str) -> str:
        if name not in files:
            files[name] = (ROOT / name).read_text()
        return files[name]

    cargo = read("Cargo.toml")
    pin = PIN.search(cargo)
    if not pin:
        raise Refused("Cargo.toml: no `=X.Y.Z` pin on laravel-rust")
    old = pin.group(1)
    if parse(new) <= parse(old):
        raise Refused(f"laravel-rust {new} isn't newer than the pinned {old}")
    if parse(new)[:2] != parse(old)[:2]:
        raise Refused(
            f"laravel-rust {new} is a new minor or major after {old}: the package starts a new "
            "line for it, re-pinned by hand (UPGRADE.md's checklist; read the framework's "
            "docs/upgrade.md)"
        )
    current = PACKAGE_VERSION.search(cargo)
    if not current:
        raise Refused("Cargo.toml: no package version")
    current = current.group(1)

    changelog = read("CHANGELOG.md")
    pending = unreleased_body(changelog)
    has_unreleased = pending is not None and pending.strip() != ""
    version = current if has_unreleased else next_version(current)

    crate = f"https://crates.io/crates/laravel-rust/{new}"
    # Without a release URL, link the crate only: a guessed release page may not exist.
    links = f"[release]({args.release_url}), [crate]({crate})" if args.release_url else f"[crate]({crate})"

    # The pin, wherever the current one is written.
    # Every pin in Cargo.toml: the dependency, and the dev-dependency that writes `package` first.
    cargo = PIN.sub(f'version = "={new}", package = "laravel-rust"', cargo)
    cargo = PIN_SNIPPET.sub(lambda m: bump_pin(m, old, new), cargo)
    cargo = WORKFLOW_PIN.sub(f'version = "={new}", package = "laravel-rust-workflow"', cargo)
    if f'"={old}"' in cargo:
        raise Refused(f"Cargo.toml: a laravel-rust pin `={old}` is written in a form this script doesn't know")
    files["Cargo.toml"] = cargo
    for name in [
        "examples/saas/Cargo.toml",
        "README.md",
        "docs/guide/installation.md",
        "docs/guide/quick-start.md",
        "docs/reference/version-pairing.md",
        "docs/database/mysql.md",
        "docs/database/postgresql.md",
        "docs/database/sqlite.md",
    ]:
        text = read(name)
        changed = PIN_SNIPPET.sub(lambda m: bump_pin(m, old, new), text)
        if changed == text:
            raise Refused(f"{name}: the pin `={old}` isn't there")
        files[name] = changed.replace(f"`laravel-rust` `={old}`", f"`laravel-rust` `={new}`")

    # The package's own version.
    if version != current:
        files["Cargo.toml"] = PACKAGE_VERSION.sub(f'version = "{version}"', files["Cargo.toml"], count=1)
        for name in [
            "README.md",
            "docs/guide/installation.md",
            "docs/guide/quick-start.md",
            "docs/database/mysql.md",
            "docs/database/postgresql.md",
            "docs/database/sqlite.md",
            "docs/database/creating-and-removing-tenants.md",
            "docs/features/testing.md",
        ]:
            files[name] = read(name).replace(f'"{current}"', f'"{version}"')
        config = read("docs/.vitepress/config.mts")
        if f"'{current}'" not in config:
            raise Refused(f"docs/.vitepress/config.mts: the version '{current}' isn't there")
        files["docs/.vitepress/config.mts"] = config.replace(f"'{current}'", f"'{version}'")

    # The pairing tables.
    label = version if version != current else "Unreleased"
    for name, row in [
        ("UPGRADE.md", f"| {label} | `={new}` |"),
        ("README.md", f"| {label} | {new} |"),
        ("docs/reference/version-pairing.md", f"| {label} | {new} |"),
    ]:
        files[name] = insert_table_row(read(name), row, name)

    note = (
        f"Pins `laravel-rust` `={new}` ({links}). "
        "**No package code changed**: the library is built and tested against the new framework "
        "version unchanged. The only edits are the pin, the version and the version tables."
    )
    if has_unreleased:
        # One framework line under Unreleased: an earlier run's is replaced.
        changelog = re.sub(r"\n### Framework\n\n- Pins `laravel-rust`[^\n]*\n", "\n", changelog, count=1)
        changed = changelog.replace(
            "## [Unreleased]\n",
            f"## [Unreleased]\n\n### Framework\n\n- {note}\n",
            1,
        )
        upgrade_section = None
    else:
        first_release = re.search(r"^## \[(?!Unreleased\])", changelog, re.M)
        if not first_release:
            raise Refused("CHANGELOG.md: no release heading")
        entry = (
            f"## [{version}] - {args.date}\n\n{note} Requires `laravel-rust` `={new}`.\n\n"
            f"### Changed\n\n- **Requires `laravel-rust` `={new}`** (was `={old}`).\n\n"
        )
        changed = changelog[: first_release.start()] + entry + changelog[first_release.start() :]
        upgrade_section = (
            f"## Upgrading to {version}\n\n"
            f"It pins `laravel-rust` `={new}`, and changes nothing else. Move both together in "
            "your `Cargo.toml`:\n\n```toml\n"
            f'laravel = {{ package = "laravel-rust", version = "={new}", default-features = false, '
            'features = ["database-postgres"] }\n'
            f'laravel-rust-tenancy = "{version}"\n```\n\n'
            "Keep your own driver feature in place of `database-postgres`.\n\n"
        )
    files["CHANGELOG.md"] = changed
    if upgrade_section:
        upgrade = files["UPGRADE.md"]
        first = re.search(r"^## Upgrading to ", upgrade, re.M)
        if not first:
            raise Refused("UPGRADE.md: no 'Upgrading to' section")
        files["UPGRADE.md"] = upgrade[: first.start()] + upgrade_section + upgrade[first.start() :]

    for name, text in files.items():
        (ROOT / name).write_text(text)
    print(f"old={old}")
    print(f"new={new}")
    print(f"version={version}")
    print(f"version_bumped={'false' if version == current else 'true'}")
    print(f"release_url={args.release_url}")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Refused as refused:
        print(f"refused: {refused}", file=sys.stderr)
        sys.exit(2)
