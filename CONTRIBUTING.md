# Contributing

## Running the tests

```bash
cargo test --all-features
```

Every suite runs on each driver: **`TENANCY_TEST_DRIVER`** selects `postgres` (the default), `mysql` or `sqlite`. Tests that need a server read it from **`TENANCY_TEST_DATABASE_URL` only**, and Redis tests from `TENANCY_TEST_REDIS_URL`. If unset, they skip locally and fail in CI. SQLite needs no server.

Some PostgreSQL tests need more than the test role, and skip without it. `TENANCY_TEST_ROLES_URL` is a role with `CREATEDB` and `CREATEROLE`, for the tests with a role per tenant. `TENANCY_TEST_POSTGRES_OTHER_ROLE_URL` is an ordinary role the test role can't manage. CI sets both: see `.github/workflows/ci.yml`.

[compose.yaml](compose.yaml) starts PostgreSQL on port 54329 and MySQL on port 33069:

```bash
docker compose up -d
```

```bash
TENANCY_TEST_DATABASE_URL=postgres://tenancy:tenancy@127.0.0.1:54329/postgres cargo test --all-features
```

```bash
TENANCY_TEST_DRIVER=mysql TENANCY_TEST_DATABASE_URL=mysql://tenancy_test:tenancy@127.0.0.1:33069/information_schema cargo test --all-features
```

```bash
TENANCY_TEST_DRIVER=sqlite cargo test --all-features
```

Setting up test users, and testing your own application with the `testing` feature, are on the [Testing](https://jonobuilds.github.io/laravel-rust-tenancy/features/testing) page.

## The pre-commit hook

Enable the pre-commit hook once per clone. It runs the same checks as CI:

```bash
git config core.hooksPath .githooks
```

When a commit touches `docs/` or a Markdown file, the hook also builds the docs site and checks its links and `#anchors` (`scripts/docs-check.sh`), which needs the site's dependencies once:

```bash
cd docs && npm ci
```

## Releasing

**Before every release**, run `scripts/docs-check.sh` along with the test suite: a release isn't ready until the docs site builds with no dead link or anchor. CI's "Docs site" check runs it on every pull request.

## Writing documentation

The documentation site's style guide is [docs/STYLE.md](docs/STYLE.md).

## Background

The design is in [SPEC.md](SPEC.md), and findings from the framework source in [NOTES.md](NOTES.md). The security reviews' reports are the `REVIEW*.md` files at the root of the repository, and the [Security reviews](https://jonobuilds.github.io/laravel-rust-tenancy/project/security-reviews) page summarises every review.
