#!/usr/bin/env bash
# Relax every `laravel-rust` pin in Cargo.toml to `>=PINNED` and resolve the newest release, for
# the scheduled re-pin check (.github/workflows/repin.yml). Run from the repository root.
#
# `laravel-rust-workflow`, which the package depends on directly for the workflow store's types
# (`laravel` doesn't re-export them), is pinned to the same version and relaxed with it.
#
# Both forms are relaxed: the dependency writes `version` first, the dev-dependency `package`
# first. Relaxing only one once left the dev-dependency on the old pin, so the run tested a graph
# holding two framework versions and reported the old one. The script now refuses a graph with
# more than one `laravel-rust`, and prints the version the build will actually use:
#
#   pinned=X.Y.Z
#   latest=A.B.C
set -euo pipefail

pin_first='version = "=[0-9][^"]*", package = "laravel-rust"'
package_first='package = "laravel-rust", version = "=[0-9][^"]*"'

pinned=$(grep -oE "$pin_first" Cargo.toml | head -n 1 | grep -oE '=[0-9][^"]*' | tr -d '=') || true
if [ -z "$pinned" ]; then
  echo "Cargo.toml: no exact laravel-rust pin" >&2
  exit 1
fi

sed -E \
  -e "s/$pin_first/version = \">=$pinned\", package = \"laravel-rust\"/" \
  -e "s/$package_first/package = \"laravel-rust\", version = \">=$pinned\"/" \
  -e "s/version = \"=[0-9][^\"]*\", package = \"laravel-rust-workflow\"/version = \">=$pinned\", package = \"laravel-rust-workflow\"/" \
  Cargo.toml > Cargo.toml.relaxed
mv Cargo.toml.relaxed Cargo.toml

if grep -E 'laravel-rust' Cargo.toml | grep -qE '"=[0-9]'; then
  echo "Cargo.toml: a laravel-rust pin is still exact after relaxing:" >&2
  grep -nE 'laravel-rust' Cargo.toml | grep -E '"=[0-9]' >&2
  exit 1
fi

cargo update -p laravel-rust -p laravel-rust-workflow >&2

versions=$(cargo metadata --format-version 1 \
  | jq -r '[.packages[] | select(.name == "laravel-rust") | .version] | unique | join(" ")')
if [ -z "$versions" ] || [ "$(wc -w <<<"$versions")" -ne 1 ]; then
  echo "The resolved graph holds laravel-rust ${versions:-nothing}, not one version" >&2
  exit 1
fi

workflow=$(cargo metadata --format-version 1 \
  | jq -r '[.packages[] | select(.name == "laravel-rust-workflow") | .version] | unique | join(" ")')
if [ "$workflow" != "$versions" ]; then
  echo "The resolved graph holds laravel-rust-workflow ${workflow:-nothing}, not laravel-rust's $versions" >&2
  exit 1
fi

echo "pinned=$pinned"
echo "latest=$versions"
