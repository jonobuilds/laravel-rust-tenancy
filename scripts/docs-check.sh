#!/bin/sh
# Build the docs site as the Docs workflow does (VitePress fails on a dead link), then check its
# #anchors (scripts/docs_anchors.py), which VitePress doesn't. Run from the repository root.
# Needs Node and `npm ci` in docs/ once.
set -e
if [ ! -d docs/node_modules ]; then
    echo "docs-check: run 'npm ci' in docs/ first (the docs site's dependencies, from its lockfile)" >&2
    exit 1
fi
(cd docs && npm run --silent build)
python3 -I scripts/docs_anchors.py docs/.vitepress/dist .
