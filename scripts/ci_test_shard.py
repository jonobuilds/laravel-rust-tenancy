#!/usr/bin/env python3
"""ci_test_shard.py DRIVER SHARD OF: the `cargo test` arguments for one of CI's parallel test jobs.

`ci_test_shard.py postgres 2 3` prints the second of three shares. Every target that
`cargo test --tests` runs is in exactly one share: they come from `cargo metadata`, so a new test
file is included without being named here. `ci_test_shard.py --check` proves it for each split in
.github/workflows/ci.yml.

The slowest go first, each to the share with the least to do. SECONDS only evens the shares out: a
file that isn't listed, or whose time has changed, still runs."""
import json
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent

# Seconds in CI on 28th December 2026: on PostgreSQL, and on the slower of MySQL and SQLite.
SECONDS = {
    "lost_lifecycle": (370, 53),
    "review10_lifecycle": (98, 56),
    "two_factor": (47, 72),
    "login_throttle": (44, 71),
    "review7_verify": (30, 0),
    "postgres_runtime_roles": (30, 0),
    "review5": (30, 14),
    "pending_tenants": (20, 0),
    "review8": (20, 11),
    "review7": (17, 0),
    "impersonation": (15, 22),
    "workflows": (14, 13),
    "handoff": (13, 19),
    "review10_locks": (13, 14),
    "failed_provisioning": (11, 1),
    "database_servers": (11, 4),
    "login_origin": (9, 14),
    "isolated_commands": (9, 9),
    "auth_replay": (7, 11),
    "handoff_placement": (5, 17),
}
OTHER = 3


def targets():
    """The names of the integration tests, and `lib`."""
    out = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=ROOT, check=True, capture_output=True, text=True,
    ).stdout
    names = []
    for package in json.loads(out)["packages"]:
        for target in package["targets"]:
            if not target["test"]:
                continue
            if "test" in target["kind"]:
                names.append(target["name"])
            elif "lib" in target["kind"]:
                names.append("lib")
            else:
                sys.exit(f"ci_test_shard: {target['name']} is a {target['kind']}, which this doesn't know how to run")
    return names


def split(names, driver, of):
    column = 0 if driver == "postgres" else 1
    seconds = {name: SECONDS.get(name, (OTHER, OTHER))[column] for name in names}
    shares = [[] for _ in range(of)]
    for name in sorted(names, key=lambda name: (-seconds[name], name)):
        min(shares, key=lambda share: sum(seconds[n] for n in share)).append(name)
    return shares


def check(names):
    workflow = (ROOT / ".github/workflows/ci.yml").read_text()
    entries = re.findall(r"\{ name: ([^,]+), driver: (\w+), .*?shard: (\d+), of: (\d+) \}", workflow)
    jobs = {}
    for name, driver, shard, of in entries:
        jobs.setdefault((name, driver, int(of)), []).append(int(shard))
    if len(entries) != workflow.count("shard: ") or {driver for _, driver, _ in jobs} != {"postgres", "mysql", "sqlite"}:
        sys.exit("ci_test_shard: the test jobs in ci.yml aren't written as this expects")
    for (name, driver, of), shards in jobs.items():
        if sorted(shards) != list(range(1, of + 1)):
            sys.exit(f"ci_test_shard: {name} is split in {of}, and has jobs for {shards}")
        run = [target for shard in shards for target in split(names, driver, of)[shard - 1]]
        if sorted(run) != sorted(names):
            sys.exit(f"ci_test_shard: {name} doesn't run every target exactly once")
        print(f"{name}: {len(run)} targets in {of} jobs, each exactly once")


def main():
    names = targets()
    if sys.argv[1:] == ["--check"]:
        return check(names)
    driver, shard, of = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    if not 1 <= shard <= of:
        sys.exit(f"ci_test_shard: there is no share {shard} of {of}")
    chosen = sorted(split(names, driver, of)[shard - 1])
    print(" ".join("--lib" if name == "lib" else f"--test {name}" for name in chosen))


main()
