# Security policy

laravel-rust-tenancy keeps tenants' data apart, so a way for one tenant to reach another's data, or for the package to run work as the wrong tenant, is a security bug. So is a configuration the package accepts at boot that it should have refused.

## Supported versions

The package is in beta. Only the newest release gets fixes, and fixes ship as a new release, not a backport.

| Version | Supported |
|---|---|
| Newest `0.2.0-beta.*` | Yes |
| Anything older | No |

## Reporting a vulnerability

**Don't open a public issue.** Report it privately through GitHub instead:

[Report a vulnerability](https://github.com/jonobuilds/laravel-rust-tenancy/security/advisories/new)

Please include the driver (PostgreSQL, MySQL or SQLite), the mode (database per tenant or single database), the package and `laravel-rust` versions, and the smallest steps that show the problem.

This is a one-maintainer project, so replies aren't instant. You should hear back within a week. Once a fix is released, the advisory is published, with credit to you if you'd like it.

## What isn't a vulnerability

[Known limits](https://jonobuilds.github.io/laravel-rust-tenancy/project/known-limits) lists what each setup can't prevent, such as raw SQL written to leave its tenant's database on SQLite. A report that one of those limits exists isn't a new vulnerability, but a way past a protection the docs say holds is.

Past reviews are listed in [Security reviews](https://jonobuilds.github.io/laravel-rust-tenancy/project/security-reviews).
