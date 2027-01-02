# Documentation style guide

How to write a page for this site. Follow it for every guide page; reference pages (configuration, console commands, errors) may be tables first.

## Page shape

1. `# Title`, a noun phrase: "PostgreSQL", "Sessions", "Quick start".
2. `## Introduction`: two or three short paragraphs in plain words. What this is, and when you'd want it. No caveats, warnings or version numbers in the first paragraph.
3. Task sections, in the order a reader needs them. Each heading is a task: "Creating tenants", "Running a command for every tenant", "Rotating passwords". Not "The roles" or "Notes".
4. `## Under the hood`, last, when there is detail that matters only to someone debugging or auditing: exact SQL, lock mechanics, measurements, test names. A reader who stops before it should still have everything they need to use the feature safely.

## Length

A feature or driver page aims for **about 1,500 words above "Under the hood"**, counting prose and not code blocks. Laravel's pages are short because the detail lives elsewhere: when a page runs long, move reference-style detail (every option, every error, every edge case) to the [reference pages](/reference/configuration), [How isolation works](/guide/how-isolation-works) or [Known limits](/project/known-limits), and link to it. The Quick start is exempt: its full files are what make it runnable.

## Writing

- **Code first, then explain it.** Show the example, then say what it does and why.
- **Short paragraphs, one idea each.** If a paragraph has a "but" and a "so", it's probably two.
- **Second person, present tense, active voice.** "You turn on `tenant_database_users`", not "it can be turned on".
- **Explain jargon the first time** on each page, in a clause: "the template connection (the connection every tenant connection copies)".
- **Bullets for lists, not for arguments.** A chain of reasoning is prose.
- **Bold sparingly**: a term being defined, or the one phrase a skimming reader must not miss. Not whole sentences.
- **Link, don't repeat.** If another page owns a topic, give one sentence and a link.

## The example app

Every example uses the same application, so a reader can paste from one page into the code from another:

| | |
|---|---|
| Tenant model | `Team`, in the central `teams` table, keyed by `slug` |
| Finder | `Teams`, written by `tenant_finder!` |
| Tenants | `acme` and `globex` |
| Central domain | `example.com`; tenants at `acme.example.com` |
| Tenant databases | prefix `tenant_`: `tenant_acme`, `tenant_globex` |
| A tenant model | `Project`, in each tenant's database |
| Central connection | `postgres` (the one `DATABASE_URL` defines); template `tenant_template` |
| Roles and users | the admin account logs in as `app`; the central database is `app_central` |

Examples are complete enough to paste: show the `use` lines, and say which file the code goes in when it isn't obvious.

## Examples that compile

The pages listed in `src/lib.rs` (`mod doc_pages`) are compiled as doctests: `cargo test --doc` runs every `rust` block on them. On those pages:

- Every fenced block names its language. Use `text` for output and `sql`, `toml`, `dotenv` or `bash` for the rest.
- A `rust` block must compile. Use `no_run` when it needs a database, and hide set-up lines with a leading `# `.
- Run `cargo test --doc` with each driver (`--no-default-features --features "postgres,testing,default-tenant"`, then `mysql`, then `sqlite`) and with `--all-features`.

Examples on other pages aren't compiled. Check them against the example app (`examples/saas`) or a scratch crate before you publish them.

## Callouts

Use `::: tip`, `::: warning` and `::: danger` only where the reader must stop and take note.

- **tip**: a shortcut or a better way. Optional reading.
- **warning**: doing the obvious thing has a cost. Name the risk in one sentence and the fix in the next.
- **danger**: data from one tenant can reach another, or data is lost. Same two sentences.

Never more than one callout in a row, and never a callout in the introduction.

## Experimental features

Mark an experimental feature the same way everywhere: the badge after its heading or title, and one sentence saying why it is experimental.

```md
# SQLite <Badge type="warning" text="Experimental" />

This feature is experimental because …
```

The sidebar entry of an experimental feature carries the same word: `Feature (experimental)`.

## What doesn't belong in a guide page

- **Release numbers, review IDs (R8-2, V7-1) and history** ("since 0.1.0-beta.6", "before this release"). They belong in the changelog, the upgrade guide and the security reviews.
- **Test names**, except in "Under the hood", where they point an auditor at the evidence.

## Moving content

Never delete a true statement. When a page is rewritten, detail that doesn't fit the reader's path moves:

- to the page's own "Under the hood";
- to [How isolation works](/guide/how-isolation-works), for how the guarantees are built;
- to [Known limits](/project/known-limits), for what the package can't do;
- to a reference page, for option lists, command flags and error names.

## Version numbers the scripts update

A dependency line is not history, so it may name versions. `scripts/repin_bump.py` rewrites them on every re-pin, and refuses unless each of these pages still has a `laravel = { package = "laravel-rust", version = "=X.Y.Z", … }` line: the README, Installation, Quick start, PostgreSQL, MySQL and SQLite. The README and Version pairing also keep their `| laravel-rust-tenancy | laravel-rust |` table. Keep those when you rewrite a page.

## Keeping links working

When a heading changes, keep its old anchor so links from other pages, the README and the code's error messages still land: `## Giving each tenant its own role {#a-postgresql-role-per-tenant}`. `scripts/docs-check.sh` fails on any anchor that no longer exists.
