#!/usr/bin/env python3
"""Check the docs site's `#anchor` links, which VitePress's dead-link check doesn't look at.

Usage: python3 -I scripts/docs_anchors.py docs/.vitepress/dist .

Checks every in-site link with a fragment in the built site (docs/.vitepress/dist), and every
absolute link to the published site in the repository's Markdown (README.md, UPGRADE.md,
CHANGELOG.md and the rest), against the ids of the built pages. A renamed heading breaks its
anchor silently otherwise. Exits 1 and lists each broken link.
"""

from __future__ import annotations

import html.parser
import pathlib
import re
import sys
import urllib.parse

BASE = "/laravel-rust-tenancy/"
SITE = "https://jonobuilds.github.io/laravel-rust-tenancy/"
SKIP = {"node_modules", ".vitepress", "target", ".git"}


class Page(html.parser.HTMLParser):
    def __init__(self) -> None:
        super().__init__()
        self.ids: set[str] = set()
        self.hrefs: list[str] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        values = dict(attrs)
        if values.get("id"):
            self.ids.add(values["id"])
        if tag == "a" and values.get("href"):
            self.hrefs.append(values["href"])


def main() -> int:
    dist, repo = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    pages: dict[str, Page] = {}
    for file in dist.rglob("*.html"):
        page = Page()
        page.feed(file.read_text())
        pages[file.relative_to(dist).as_posix()] = page
    if not pages:
        print(f"no pages under {dist}: build the site first")
        return 1

    def page_for(path: str) -> str | None:
        path = path.removeprefix(BASE).strip("/")
        for candidate in (path, f"{path}.html", f"{path}/index.html") if path else ("index.html",):
            if candidate in pages:
                return candidate
        return None

    broken: set[str] = set()
    for name, page in pages.items():
        for href in page.hrefs:
            url = urllib.parse.urlparse(href)
            if url.scheme or not url.fragment:
                continue
            if not url.path:
                target = name
            elif url.path.startswith("/"):
                target = page_for(url.path)
            else:
                target = page_for(urllib.parse.urljoin(f"{BASE}{name}", url.path))
            fragment = urllib.parse.unquote(url.fragment)
            if target is None:
                broken.add(f"{name}: {href} (no such page)")
            elif fragment not in pages[target].ids:
                broken.add(f"{name}: {href} (no #{fragment} on {target})")

    for markdown in repo.rglob("*.md"):
        if SKIP.intersection(markdown.parts):
            continue
        for match in re.finditer(re.escape(SITE) + r'([^)\s>"`]*)', markdown.read_text()):
            url = urllib.parse.urlparse(match.group(0))
            target = page_for(url.path)
            where = markdown.relative_to(repo)
            if target is None:
                broken.add(f"{where}: {match.group(0)} (no such page)")
            elif url.fragment and urllib.parse.unquote(url.fragment) not in pages[target].ids:
                broken.add(f"{where}: {match.group(0)} (no #{url.fragment})")

    print(f"docs anchors: {len(pages)} pages checked")
    for line in sorted(broken):
        print(f"broken: {line}")
    return 1 if broken else 0


if __name__ == "__main__":
    sys.exit(main())
