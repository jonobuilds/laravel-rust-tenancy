#!/usr/bin/env python3
"""check_repin_servers.py: fails unless the daily framework check (.github/workflows/repin.yml) gives
the tests the same servers and settings as ci.yml.

Both jobs hold them in one run of lines, from `services:` to the checkout: the services, the
`TENANCY_TEST_*` variables and the steps that set the servers up. Those lines must be the same,
apart from comments. When they weren't, the daily check failed on every framework version."""
import difflib
import pathlib
import sys

WORKFLOWS = pathlib.Path(__file__).resolve().parent.parent / ".github/workflows"


def servers(file, job):
    lines = (WORKFLOWS / file).read_text().splitlines()
    try:
        start = lines.index("    services:", lines.index(f"  {job}:"))
        end = lines.index("      - uses: actions/checkout@v7", start)
    except ValueError:
        sys.exit(f"check_repin_servers: {file}'s `{job}` job isn't written as this expects")
    return [line for line in lines[start:end] if line.strip() and not line.lstrip().startswith("#")]


ci = servers("ci.yml", "test-shards")
repin = servers("repin.yml", "latest-framework")
if ci != repin:
    print("\n".join(difflib.unified_diff(ci, repin, "ci.yml", "repin.yml", lineterm="")))
    sys.exit("check_repin_servers: copy ci.yml's test servers and settings to repin.yml")
print(f"repin.yml sets the tests up as ci.yml does ({len(ci)} lines)")
