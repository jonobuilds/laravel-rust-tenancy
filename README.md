<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/lockup-dark.svg">
    <img src=".github/assets/lockup.svg" alt="laravel-rust-tenancy" width="480">
  </picture>
</p>

# laravel-rust-tenancy

[![crates.io](https://img.shields.io/crates/v/laravel-rust-tenancy.svg)](https://crates.io/crates/laravel-rust-tenancy)
[![docs.rs](https://img.shields.io/docsrs/laravel-rust-tenancy)](https://docs.rs/laravel-rust-tenancy)
[![CI](https://github.com/jonobuilds/laravel-rust-tenancy/actions/workflows/ci.yml/badge.svg)](https://github.com/jonobuilds/laravel-rust-tenancy/actions/workflows/ci.yml)
[![Licence: MIT](https://img.shields.io/badge/licence-MIT-blue.svg)](LICENSE)

Multi-tenancy for [Laravel Rust](https://laravel.com/rust/docs). Each tenant gets its own database, on PostgreSQL, MySQL or SQLite, and everything a request, job or command does for a tenant runs against that database.

The package fails closed: when it can't be sure which tenant some work belongs to, it stops with an error instead of guessing, and an unsafe configuration stops the application from booting.

It's an unofficial package, in beta, and not affiliated with or endorsed by Laravel.

**Documentation: [jonobuilds.github.io/laravel-rust-tenancy](https://jonobuilds.github.io/laravel-rust-tenancy/)**

## Installation

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.2.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.2.0-beta.6"
```

Then follow the [Quick start](https://jonobuilds.github.io/laravel-rust-tenancy/guide/quick-start). For MySQL or SQLite, see [Installation](https://jonobuilds.github.io/laravel-rust-tenancy/guide/installation). The [example app](examples/saas) is a complete, runnable application.

Each release supports exactly one `laravel-rust` version, so upgrade the two together:

| `laravel-rust-tenancy` | `laravel-rust` |
|---|---|
| 0.2.0-beta.6 | 0.2.0 |
| 0.2.0-beta.5 | 0.2.0 |
| 0.2.0-beta.4 | 0.2.0 |
| 0.2.0-beta.3 | 0.2.0 |
| 0.2.0-beta.2 | 0.2.0 |
| 0.2.0-beta.1 | 0.2.0 |
| 0.1.0-beta.10 | 0.1.6 (last release for 0.1) |

Earlier releases are listed in [Version pairing](https://jonobuilds.github.io/laravel-rust-tenancy/reference/version-pairing).

## Links

- [Introduction](https://jonobuilds.github.io/laravel-rust-tenancy/guide/introduction) and [Choosing a mode](https://jonobuilds.github.io/laravel-rust-tenancy/database/choosing-a-mode): what's supported on each driver
- [How isolation works](https://jonobuilds.github.io/laravel-rust-tenancy/guide/how-isolation-works) and [Known limits](https://jonobuilds.github.io/laravel-rust-tenancy/project/known-limits)
- [Security reviews](https://jonobuilds.github.io/laravel-rust-tenancy/project/security-reviews)
- [API on docs.rs](https://docs.rs/laravel-rust-tenancy)
- [Changelog](CHANGELOG.md) and [upgrade guide](UPGRADE.md)
- [Contributing](CONTRIBUTING.md): running the tests, and the pre-commit hook

## Licence

MIT. See [LICENSE](LICENSE).
