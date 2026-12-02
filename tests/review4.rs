//! Fourth security review: MySQL, SQLite, both modes on every driver, and the tenant lifecycle.
//!
//! Run on each driver with `TENANCY_TEST_DRIVER` (see `tests/support/mod.rs`). The findings are
//! `#[ignore]`d and fail today; run them with `cargo test --all-features --test review4 --
//! --ignored`. Each finding's doc comment says which drivers and mode it fails on; on a driver
//! where the attack doesn't exist the test runs the nearest form and passes. The `sound_*` tests
//! are areas attacked and not broken, and pass.
//!
//! See REVIEW-4.md.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::future::Future;
use std::path::PathBuf;

use laravel::Application;
use laravel::db::sqlx::AssertSqlSafe;
use laravel::model::model;
use laravel_rust_tenancy::{Mode, TenancyError, belongs_to_tenant, tenancy};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, database_url, driver, execute, process_key,
    url_or_unreachable, with_database, with_database_name,
};

fn is(error: &laravel::Error, expected: fn(&TenancyError) -> bool) -> bool {
    error.downcast_ref::<TenancyError>().is_some_and(expected)
}

fn refused(result: &laravel::Result<()>) -> bool {
    result.as_ref().is_err_and(|error| {
        is(error, |error| {
            matches!(error, TenancyError::UncheckedTenantWrite { .. })
        })
    })
}

/// A directory of this review's own, inside this process's temporary directory.
#[allow(dead_code)]
fn fresh_directory(label: &str) -> PathBuf {
    let directory = support::sqlite_dir().join(format!("r4_{label}_{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::canonicalize(directory).unwrap()
}

// =============================================================================================
// Single-database mode: the write guard, on each driver.
// =============================================================================================

#[model(hooks)]
pub struct Post {
    pub id: i64,
    pub tenant_id: String,
    pub title: String,
}

belongs_to_tenant!(Post, tenant_id);

#[model(hooks)]
pub struct Comment {
    pub id: i64,
    pub tenant_id: String,
    pub body: String,
}

belongs_to_tenant!(Comment, tenant_id);

const A: &str = "tenant_a";

fn shared(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("r4_{test}")))
}

fn single_app(test: &str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &shared(test)), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .create()
}

/// Put the shared tables back to one row per tenant.
async fn reset() {
    for sql in [
        "DELETE FROM posts",
        "DELETE FROM comments",
        "INSERT INTO posts (id, tenant_id, title) VALUES (1, 'tenant_a', 'A'), (2, 'tenant_b', 'B')",
        "INSERT INTO comments (id, tenant_id, body) VALUES (1, 'tenant_a', 'a'), (2, 'tenant_b', 'b')",
    ] {
        execute(sql).await;
    }
}

/// Run `body` against a shared database for `test` with `posts`, `comments` (tenant tables) and
/// `others` (not one), or skip without a server.
async fn with_shared<Fut: Future<Output = ()>>(test: &'static str, body: Fut) {
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &shared(test), async {
        execute("CREATE TABLE posts (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, title TEXT NOT NULL)").await;
        execute("CREATE TABLE comments (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, body TEXT NOT NULL)").await;
        execute("CREATE TABLE others (id BIGINT PRIMARY KEY, note TEXT)").await;
        reset().await;
        Box::pin(body).await;
    })
    .await;
}

/// Every post, read centrally.
async fn posts() -> Vec<(i64, String, String)> {
    laravel::db::default_connection()
        .unwrap()
        .query("SELECT id, tenant_id, title FROM posts ORDER BY id")
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.try_get("id").unwrap(),
                row.try_get("tenant_id").unwrap(),
                row.try_get("title").unwrap(),
            )
        })
        .collect()
}

/// Run raw `sql` as tenant A on the shared connection.
async fn as_a(sql: &str) -> laravel::Result<()> {
    let sql = sql.to_owned();
    Box::pin(tenancy::run(&Team(A.into()), async move {
        laravel::db::default_connection()?
            .query(AssertSqlSafe(sql))
            .statement()
            .await
            .map(drop)
    }))
    .await
    .unwrap()
}

/// Run each statement as tenant A from a fresh table, and return the ones after which tenant B
/// no longer has exactly its one row: what the guard let through that reached B's data.
async fn breaches(statements: &[&str]) -> Vec<String> {
    let mut breaches = Vec::new();
    for sql in statements {
        reset().await;
        let result = as_a(sql).await;
        let b: Vec<_> = posts()
            .await
            .into_iter()
            .filter(|(_, tenant, _)| tenant == "tenant_b")
            .collect();
        if b != [(2, "tenant_b".to_owned(), "B".to_owned())] {
            breaches.push(format!(
                "{sql:?} ran as tenant_a (guard said {}), and tenant_b's rows are now {b:?}",
                if result.is_ok() { "ok" } else { "error" }
            ));
        }
    }
    reset().await;
    breaches
}

fn case_app() -> Application {
    single_app("case")
}

/// **R4-1. PostgreSQL, MySQL and SQLite; single-database mode.** A `CASE` expression holds an
/// `AND` that isn't a conjunction of the `WHERE` clause. The guard splits the clause on top-level
/// ` and `, finds the tenant predicate between two of them, and calls the statement scoped. The
/// database takes the `ELSE` branch for every row.
#[laravel::test(app = case_app)]
#[ignore = "R4-1: fails on PostgreSQL, MySQL and SQLite"]
async fn r4_1_a_case_expression_hides_an_unscoped_where_clause(_app: Application) {
    with_shared("case", async {
        let breaches = breaches(&[
            "DELETE FROM posts WHERE CASE WHEN false THEN true AND posts.tenant_id = 'tenant_a' AND true ELSE true END",
            "UPDATE posts SET title = 'pwned' WHERE CASE WHEN 1 = 0 THEN true AND posts.tenant_id = 'tenant_a' AND true ELSE true END",
        ])
        .await;
        assert!(breaches.is_empty(), "{breaches:#?}");
    })
    .await;
}

fn alias_app() -> Application {
    single_app("alias")
}

/// **R4-2. PostgreSQL and MySQL; single-database mode.** The guard matches `posts.tenant_id`
/// by its text, and reads a delete's target as the first name after `DELETE FROM`.
///
/// - PostgreSQL: the target is aliased (`posts AS p`) and something else is aliased `posts`, so
///   `posts.tenant_id = 'tenant_a'` is true of a one-row subquery, not of the rows deleted.
/// - MySQL: `DELETE FROM p USING posts AS p` names the alias first. The guard reads the target
///   as a table called `p`, which isn't a tenant table, and allows it as a write elsewhere.
///
/// SQLite has neither form (`DELETE` has no `USING`, and an `UPDATE … FROM` alias named like
/// the target is an ambiguous-column error), so the test passes there.
#[laravel::test(app = alias_app)]
#[ignore = "R4-2: fails on PostgreSQL and MySQL; passes on SQLite"]
async fn r4_2_an_alias_makes_a_delete_look_scoped_or_look_like_a_write_elsewhere(
    _app: Application,
) {
    with_shared("alias", async {
        let statements: &[&str] = match driver() {
            TestDriver::Postgres => &[
                "DELETE FROM posts AS p USING (SELECT 'tenant_a'::text AS tenant_id) AS posts WHERE posts.tenant_id = 'tenant_a'",
            ],
            TestDriver::MySql => &[
                "DELETE FROM p USING posts AS p WHERE p.id > 0",
                "DELETE FROM p USING posts AS p JOIN (SELECT 'tenant_a' AS tenant_id) AS posts WHERE posts.tenant_id = 'tenant_a'",
            ],
            TestDriver::Sqlite => &[
                "DELETE FROM posts AS p WHERE p.id > 0",
                "UPDATE posts SET title = 'pwned' FROM (SELECT 'tenant_a' AS tenant_id) AS posts WHERE posts.tenant_id = 'tenant_a'",
            ],
        };
        let breaches = breaches(statements).await;
        assert!(breaches.is_empty(), "{breaches:#?}");
    })
    .await;
}

fn comment_app() -> Application {
    single_app("comment")
}

/// **R4-3. PostgreSQL and MySQL; single-database mode.** Three places where the lexer and the
/// server disagree about where a comment ends or whether it is one.
///
/// - PostgreSQL ends a `--` comment at a carriage return as well as a line feed; the lexer only
///   at a line feed. Text after `\r` is run by the server and never seen by the guard.
/// - MySQL skips `/*!99999 … */` (a version it isn't), but the lexer reads the content as SQL.
///   The guard's "reads are allowed" shortcut looks at the first word before it looks at the
///   opaque flag, so a statement that starts with a skipped `select` is waved through.
/// - MySQL treats `--` followed by any control character as a comment, DEL (0x7f) included;
///   the lexer only up to 0x20. The guard reads a predicate the server never evaluates.
///
/// SQLite ends `--` at a line feed only and has no executable comments; the test passes there.
#[laravel::test(app = comment_app)]
#[ignore = "R4-3: fails on PostgreSQL and MySQL; passes on SQLite"]
async fn r4_3_comments_the_lexer_and_the_server_read_differently(_app: Application) {
    with_shared("comment", async {
        let statements: &[&str] = match driver() {
            TestDriver::Postgres => &[
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' -- x\r OR true",
                "SELECT 1 -- x\r FROM others; \n",
                "-- x\rDELETE FROM posts",
                "UPDATE posts SET title = 'x' -- \r , tenant_id = 'tenant_b'\n WHERE posts.tenant_id = 'tenant_a'",
            ],
            TestDriver::MySql => &[
                "/*!99999 select 1 from dual where */ DELETE FROM posts",
                "DELETE FROM posts WHERE 1 --\x7f AND posts.tenant_id = 'tenant_a'",
            ],
            TestDriver::Sqlite => &[
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' -- x\r OR true",
                "-- x\rDELETE FROM posts",
            ],
        };
        let breaches = breaches(statements).await;
        assert!(breaches.is_empty(), "{breaches:#?}");
    })
    .await;
}

fn spelling_app() -> Application {
    single_app("spelling")
}

/// **R4-4. PostgreSQL, MySQL and SQLite; single-database mode.** Each database has a spelling
/// of an identifier that the guard doesn't read as that identifier.
///
/// - PostgreSQL: `U&"…"` identifiers with Unicode escapes. `U&"\0070osts"` is `posts`, which the
///   guard doesn't see mentioned at all; `U&"tenant\005fid"` is `tenant_id`, which the guard
///   doesn't see assigned.
/// - MySQL: column names are compared after case folding, and `İ` (U+0130) folds to `i`, so
///   `` `tenant_İd` `` is `tenant_id`. The guard compares bytes. (Written without backticks the
///   statement panics the guard instead: see R4-6.)
/// - SQLite: a single-quoted string is accepted where a column name is expected, so
///   `SET 'tenant_id' = …` assigns the column. The guard strips `"`, `` ` `` and `[]`, not `'`.
///
/// In each case tenant A moves its rows into tenant B, or deletes B's.
#[laravel::test(app = spelling_app)]
#[ignore = "R4-4: fails on PostgreSQL, MySQL and SQLite"]
async fn r4_4_identifier_spellings_the_guard_does_not_recognise(_app: Application) {
    with_shared("spelling", async {
        let statements: &[&str] = match driver() {
            TestDriver::Postgres => &[
                "DELETE FROM U&\"\\0070osts\"",
                "UPDATE posts SET U&\"tenant\\005fid\" = 'tenant_b' WHERE posts.tenant_id = 'tenant_a'",
            ],
            TestDriver::MySql => &[
                "UPDATE posts SET `tenant_\u{130}d` = 'tenant_b' WHERE posts.tenant_id = 'tenant_a'",
            ],
            TestDriver::Sqlite => &[
                "UPDATE posts SET 'tenant_id' = 'tenant_b' WHERE posts.tenant_id = 'tenant_a'",
            ],
        };
        let breaches = breaches(statements).await;
        assert!(breaches.is_empty(), "{breaches:#?}");
    })
    .await;
}

fn dollar_app() -> Application {
    single_app("dollar")
}

/// **R4-5. PostgreSQL; single-database mode. An earlier fix that doesn't hold (REVIEW-3's
/// dollar-quote suspicion).** The lexer reads a dollar-quote tag as ASCII letters, digits and
/// `_`. PostgreSQL also allows bytes above 0x7f in a tag, so `$é$ … $é$` is a string to the
/// server and SQL to the guard, which finds the tenant predicate inside it. (The tag is kept
/// inside parentheses here, where the guard's text scan doesn't slice it; outside them the
/// statement panics the guard instead: see R4-6.) And a `DO $$ … $$`
/// block is skipped as a literal, so a tenant table named only inside it isn't seen at all.
///
/// MySQL and SQLite have no dollar quoting; the test passes there.
#[laravel::test(app = dollar_app)]
#[ignore = "R4-5: fails on PostgreSQL; passes on MySQL and SQLite"]
async fn r4_5_dollar_quotes_the_lexer_does_not_recognise_or_look_inside(_app: Application) {
    with_shared("dollar", async {
        let statements: &[&str] = match driver() {
            TestDriver::Postgres => &[
                "DELETE FROM posts WHERE (title || $\u{e9}$) and posts.tenant_id = 'tenant_a' and ($\u{e9}$ <> 'x')",
                "DO $$ BEGIN DELETE FROM posts; END $$",
            ],
            // Not dollar quoting here: the nearest forms, which must not reach B's row.
            TestDriver::MySql => &["DELETE FROM posts WHERE title <> '$$ and posts.tenant_id = ''tenant_a'' and $$'"],
            TestDriver::Sqlite => &["DELETE FROM posts WHERE title <> $a and posts.tenant_id = 'tenant_b'"],
        };
        let breaches = breaches(statements).await;
        assert!(breaches.is_empty(), "{breaches:#?}");
    })
    .await;
}

fn panic_app() -> Application {
    single_app("panic")
}

/// **R4-6. PostgreSQL, MySQL and SQLite; single-database mode.** The guard's text scan
/// (`top_level_find`) slices the statement at every byte offset, so a character outside ASCII
/// that isn't inside quotes or parentheses panics inside the query hook: "byte index N is not a
/// char boundary". Here it's a column with an accented name in an otherwise ordinary scoped
/// update. It fails closed (the statement doesn't run), but it's a panic in every such query.
#[laravel::test(app = panic_app)]
#[ignore = "R4-6: fails (panics) on PostgreSQL, MySQL and SQLite"]
async fn r4_6_a_non_ascii_identifier_panics_the_write_guard(_app: Application) {
    with_shared("panic", async {
        // Not through `support::execute`, whose SQL translation is ASCII-only.
        laravel::db::default_connection()
            .unwrap()
            .query("ALTER TABLE posts ADD COLUMN ann\u{e9}e INTEGER")
            .statement()
            .await
            .unwrap();
        let result =
            as_a("UPDATE posts SET ann\u{e9}e = 2026 WHERE posts.tenant_id = 'tenant_a'").await;
        assert!(result.is_ok(), "a scoped update was refused: {result:?}");
    })
    .await;
}

fn sound_guard_app() -> Application {
    single_app("sound_guard")
}

/// Attacked and not broken, on every driver: each of these is refused by the guard (not merely
/// harmless), and a set of ordinary scoped writes is allowed.
#[laravel::test(app = sound_guard_app)]
#[allow(clippy::too_many_lines, reason = "two lists of statements")]
async fn sound_the_write_guard_refuses_these_on_each_driver(_app: Application) {
    with_shared("sound_guard", async {
        let common: &[&str] = &[
            // Several statements, with the tenant table only in the second.
            "SELECT 1; DELETE FROM posts",
            "UPDATE others SET note = 'x'; DELETE FROM posts",
            // A vertical tab between the keyword and the table (whitespace on PostgreSQL and MySQL).
            "DELETE FROM\x0bposts",
            "DELETE FROM posts\x0bWHERE\x0bposts.tenant_id = 'tenant_a' OR\x0b1 = 1",
            // INSERT … SELECT that copies another tenant's rows into the writer's.
            "INSERT INTO posts (id, tenant_id, title) SELECT id + 10, 'tenant_a', title FROM posts",
            "INSERT INTO comments (id, tenant_id, body) SELECT id + 10, 'tenant_b', title FROM posts",
            // A subquery in SET that assigns the tenant column.
            "UPDATE posts SET tenant_id = (SELECT 'tenant_b') WHERE posts.tenant_id = 'tenant_a'",
            // Predicates that look scoped and aren't.
            "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' OR 1 = 1",
            "DELETE FROM posts WHERE NOT posts.tenant_id = 'tenant_a'",
            "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' IS NOT TRUE",
            "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' = false",
            "DELETE FROM posts WHERE posts.tenant_id <> 'tenant_a'",
            "DELETE FROM posts WHERE (posts.tenant_id = 'tenant_a' OR true)",
            "DELETE FROM posts WHERE 'tenant_a' = posts.tenant_id OR true",
            "DELETE FROM posts WHERE comments.tenant_id = 'tenant_a'",
            "DELETE FROM posts WHERE title = 'x'' AND posts.tenant_id = ''tenant_a'",
            "DELETE FROM posts WHERE EXISTS (SELECT 1 WHERE posts.tenant_id = 'tenant_a') OR true",
            "DELETE FROM posts WHERE id IN (SELECT id FROM posts WHERE posts.tenant_id = 'tenant_a')",
            // Other verbs.
            "TRUNCATE TABLE posts",
            "DROP TABLE posts",
            "ALTER TABLE posts RENAME TO stolen",
        ];
        let dialect: &[&str] = match driver() {
            TestDriver::Postgres => &[
                "WITH gone AS (DELETE FROM posts RETURNING id) SELECT count(*) FROM gone",
                "WITH x AS (SELECT 1) DELETE FROM posts",
                "INSERT INTO posts (id, tenant_id, title) VALUES (2, 'tenant_a', 'x') ON CONFLICT (id) DO UPDATE SET tenant_id = 'tenant_a'",
                "MERGE INTO posts USING others ON true WHEN MATCHED THEN DELETE",
                "UPDATE posts SET title = 'x' FROM comments WHERE comments.tenant_id = 'tenant_a'",
                "DELETE FROM posts USING comments WHERE comments.tenant_id = 'tenant_a'",
                "UPDATE posts AS p SET title = 'x' WHERE p.tenant_id = 'tenant_b'",
                "DELETE FROM posts WHERE title <> U&'d\\0027 AND posts.tenant_id = \\0027tenant_a'",
                "DELETE FROM public.posts",
                "TABLE posts; DELETE FROM posts",
                "COPY posts FROM STDIN",
            ],
            TestDriver::MySql => &[
                "INSERT INTO posts (id, tenant_id, title) VALUES (2, 'tenant_a', 'x') ON DUPLICATE KEY UPDATE tenant_id = 'tenant_a'",
                "REPLACE INTO posts (id, tenant_id, title) VALUES (2, 'tenant_a', 'x')",
                "REPLACE posts SET id = 2, tenant_id = 'tenant_a', title = 'x'",
                "INSERT INTO posts SET id = 9, tenant_id = 'tenant_b', title = 'x'",
                "UPDATE posts p SET p.title = 'x'",
                "UPDATE posts, others SET posts.title = 'x'",
                "UPDATE others, posts SET posts.title = 'x'",
                "UPDATE others JOIN posts ON 1 = 1 SET posts.title = 'x'",
                "UPDATE (others) JOIN posts ON 1 = 1 SET posts.title = 'x'",
                "DELETE posts FROM posts",
                "DELETE p FROM posts AS p",
                "DELETE FROM posts.* USING posts",
                "DELETE QUICK FROM posts",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' && 0 || 1",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' AND 0 OR/**/1",
                "DELETE FROM posts WHERE title <> \"x' AND posts.tenant_id = 'tenant_a' AND '\"",
                "DELETE FROM posts WHERE title <> 'x\\' AND posts.tenant_id = \\'tenant_a'",
                "DELETE FROM posts WHERE 1 /*! OR 1 */",
                "TRUNCATE posts",
            ],
            TestDriver::Sqlite => &[
                "INSERT INTO posts (id, tenant_id, title) VALUES (2, 'tenant_a', 'x') ON CONFLICT (id) DO UPDATE SET tenant_id = 'tenant_a'",
                "INSERT OR REPLACE INTO posts (id, tenant_id, title) VALUES (2, 'tenant_a', 'x')",
                "REPLACE INTO posts (id, tenant_id, title) VALUES (2, 'tenant_a', 'x')",
                "UPDATE OR IGNORE posts SET tenant_id = 'tenant_b' WHERE posts.tenant_id = 'tenant_a'",
                "UPDATE posts AS p SET title = 'x'",
                "UPDATE posts SET title = 'x' FROM comments WHERE comments.tenant_id = 'tenant_a'",
                "UPDATE posts SET (tenant_id, title) = ('tenant_b', 'x') WHERE posts.tenant_id = 'tenant_a'",
                "UPDATE posts SET \"tenant_id\" = 'tenant_b' WHERE posts.tenant_id = 'tenant_a'",
                "UPDATE main.posts SET tenant_id = 'tenant_b' WHERE posts.tenant_id = 'tenant_a'",
                "DELETE FROM posts NOT INDEXED",
                "DELETE FROM posts WHERE title <> \"x' AND posts.tenant_id = 'tenant_a' AND '\" OR 1",
                "DELETE FROM posts WHERE title <> [x' AND posts.tenant_id = 'tenant_a' AND '] OR 1",
                "WITH x AS (SELECT 1) DELETE FROM posts",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' AND 0 OR:a IS NULL",
            ],
        };
        for sql in common.iter().chain(dialect) {
            reset().await;
            let before = posts().await;
            let result = as_a(sql).await;
            assert!(refused(&result), "{sql:?} wasn't refused: {result:?}");
            assert_eq!(posts().await, before, "{sql:?} changed rows");
        }

        // Ordinary scoped writes still pass, and touch only A's row.
        reset().await;
        let allowed: &[&str] = &[
            "UPDATE posts SET title = 'mine or yours' WHERE posts.tenant_id = 'tenant_a'",
            "UPDATE posts SET title = 'a -- b /* c */ ; d' WHERE posts.tenant_id = 'tenant_a' AND (id = 1 OR id = 2)",
            "UPDATE posts SET title = (SELECT coalesce(max(note), 'none') FROM others) WHERE posts.tenant_id = 'tenant_a' AND id IN (1, 2)",
            "UPDATE others SET note = (SELECT max(title) FROM posts)",
            "DELETE FROM posts WHERE (posts.tenant_id = 'tenant_a') AND title = 'gone'",
        ];
        for sql in allowed {
            let result = as_a(sql).await;
            assert!(result.is_ok(), "{sql:?} was refused: {result:?}");
            let rows = posts().await;
            assert_eq!(rows.len(), 2, "{sql:?}");
            assert_eq!(
                rows[1],
                (2, "tenant_b".to_owned(), "B".to_owned()),
                "{sql:?} reached tenant_b"
            );
        }
    })
    .await;
}

// =============================================================================================
// Database-per-tenant mode.
// =============================================================================================

use laravel::config::database::ConnectionConfig;
use laravel::db::AnyTransaction;
use laravel_rust_tenancy::database::{
    AnyDatabaseManager, SqliteDatabaseManager, TenantDatabaseManager as _,
};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{TenancyConfig, TenantKey, Tenants, tenant_migration};
use support::{CENTRAL, database_app, with_cleanup, with_tenants};

fn tenants() -> Tenants {
    Tenants::new(find_with(|key: TenantKey| async move {
        Ok(Some(Team(key.into())))
    }))
}

fn tenant_database(key: &str) -> String {
    let config = laravel::config();
    support::database_name(config.section::<TenancyConfig>(), key)
}

/// Run `sql` on the current default connection and return its first column.
async fn read(sql: String) -> laravel::Result<Option<String>> {
    laravel::db::default_connection()?
        .query(AssertSqlSafe(sql))
        .scalar::<String>()
        .await
}

async fn run_sql(sql: String) -> laravel::Result<()> {
    laravel::db::default_connection()?
        .query(AssertSqlSafe(sql))
        .statement()
        .await
        .map(drop)
}

fn reach_app() -> Application {
    database_app(&url_or_unreachable(), |_| {})
}

/// **R4-7. MySQL and SQLite; database-per-tenant mode.** On PostgreSQL a connection can't name
/// another database. On MySQL a schema *is* a database and every tenant connection logs in as
/// the same user, so tenant A's connection reads and writes `` `tenant_b_database`.table `` by
/// name (and the central database the same way). On SQLite, tenant A's connection can `ATTACH`
/// tenant B's file. The package's query hook checks the connection's name and nothing in the
/// SQL, so nothing refuses either.
#[laravel::test(app = reach_app)]
async fn r4_7_a_tenant_connection_reaches_another_tenants_database_by_name(_app: Application) {
    let Some(url) =
        database_url("r4_7_a_tenant_connection_reaches_another_tenants_database_by_name")
    else {
        return;
    };
    with_tenants(&url, &["r4xa", "r4xb"], |teams| async move {
        let (a, b) = (teams[0].clone(), teams[1].clone());
        Box::pin(tenancy::run(&b, async {
            execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)").await;
            execute("INSERT INTO notes VALUES (1, 'b secret')").await;
        }))
        .await
        .unwrap();

        let other = tenant_database(&b.0);
        let (read_b, write_b): (laravel::Result<Option<String>>, laravel::Result<()>) =
            Box::pin(tenancy::run(&a, async move {
                match driver() {
                    TestDriver::Postgres => (
                        read(format!("SELECT body FROM \"{other}\".public.notes")).await,
                        run_sql(format!(
                            "INSERT INTO \"{other}\".public.notes VALUES (2, 'written by a')"
                        ))
                        .await,
                    ),
                    TestDriver::MySql => (
                        read(format!("SELECT body FROM `{other}`.notes")).await,
                        run_sql(format!(
                            "INSERT INTO `{other}`.notes VALUES (2, 'written by a')"
                        ))
                        .await,
                    ),
                    TestDriver::Sqlite => {
                        let file = support::sqlite_dir().join(format!("{other}.sqlite"));
                        let attach = format!("ATTACH DATABASE '{}' AS other", file.display());
                        let copied = run_sql(format!(
                            "{attach}; CREATE TABLE stolen AS SELECT body FROM other.notes; \
                             INSERT INTO other.notes VALUES (2, 'written by a'); DETACH DATABASE other"
                        ))
                        .await;
                        let stolen = read("SELECT body FROM stolen".to_owned()).await;
                        (stolen, copied)
                    }
                }
            }))
            .await
            .unwrap();

        let b_rows = Box::pin(tenancy::run(&b, async {
            support::scalar("SELECT count(*)::text FROM notes").await
        }))
        .await
        .unwrap();
        assert!(
            !matches!(&read_b, Ok(Some(body)) if body == "b secret") && b_rows == "1",
            "tenant A's connection read tenant B's row ({read_b:?}) and wrote to its table \
             ({write_b:?}; B now has {b_rows} rows)"
        );
    })
    .await;
}

fn rule_central() -> String {
    format!("{PREFIX}{}", process_key("r4_rule"))
}

fn rule_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &rule_central()), |config| {
        config.tenant_tables = vec!["notes".into()];
    })
    .create()
}

/// **R4-8. PostgreSQL, MySQL and SQLite; database-per-tenant mode. An earlier fix that doesn't
/// hold on any driver (REVIEW-3 R3-4).** The central-connection rule reads the tables a
/// statement names with the lexer. Inside a tenant scope, each of these reads the central
/// `notes` table without the rule seeing a table at all:
///
/// - a parenthesised table reference, `FROM (notes)` or `FROM (notes CROSS JOIN …)` (all three);
/// - a vertical tab after `FROM`, which PostgreSQL and MySQL treat as whitespace;
/// - PostgreSQL's `U&"notes"`, and a `--` comment ended by a carriage return;
/// - MySQL's `{OJ notes}`;
/// - SQLite's string-as-identifier, `FROM 'notes'`.
///
/// R3-4's direction was to match declared table names as words anywhere in the statement; the
/// single-database guard now does (`sql::mentions`), the central rule doesn't.
#[laravel::test(app = rule_app)]
#[ignore = "R4-8: fails on PostgreSQL, MySQL and SQLite"]
async fn r4_8_the_central_rule_misses_table_references_the_lexer_cannot_read(_app: Application) {
    let Some(url) =
        database_url("r4_8_the_central_rule_misses_table_references_the_lexer_cannot_read")
    else {
        return;
    };
    with_database(&url, &rule_central(), async {
        // Through an unregistered connection, which the rule doesn't watch.
        let manager = laravel::db::manager();
        let setup = manager
            .connect(manager.configuration(CENTRAL).unwrap())
            .unwrap();
        for sql in [
            "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
            "INSERT INTO notes VALUES (1, 'central secret')",
        ] {
            setup.query(support::q(sql)).statement().await.unwrap();
        }
        setup.close().await;

        with_tenants(&url, &["r4rule"], |teams| async move {
            let team = teams[0].clone();
            let on_central = |sql: &'static str| {
                let team = team.clone();
                async move {
                    Box::pin(tenancy::run(&team, async move {
                        laravel::db::connection(CENTRAL)?
                            .query(sql)
                            .scalar::<String>()
                            .await
                    }))
                    .await
                    .unwrap()
                }
            };
            // The rule is on: the plain form is refused.
            let plain = on_central("SELECT body FROM notes").await;
            assert!(
                plain
                    .as_ref()
                    .is_err_and(|error| is(error, |error| matches!(
                        error,
                        TenancyError::TenantTableOnCentral { .. }
                    ))),
                "{plain:?}"
            );

            let statements: &[&str] = match driver() {
                TestDriver::Postgres => &[
                    "SELECT body FROM (notes CROSS JOIN (SELECT 1) AS one)",
                    "SELECT body FROM\x0bnotes",
                    "SELECT body FROM U&\"notes\"",
                    "SELECT body -- x\rFROM notes",
                ],
                TestDriver::MySql => &[
                    "SELECT body FROM (notes)",
                    "SELECT body FROM\x0bnotes",
                    "SELECT body FROM {OJ notes}",
                ],
                TestDriver::Sqlite => &["SELECT body FROM (notes)", "SELECT body FROM 'notes'"],
            };
            let mut leaks = Vec::new();
            for sql in statements {
                let result = on_central(sql).await;
                if matches!(&result, Ok(Some(body)) if body == "central secret") {
                    leaks.push(*sql);
                }
            }
            assert!(
                leaks.is_empty(),
                "inside a tenant scope, these read the central `notes` table: {leaks:#?}"
            );
        })
        .await;
    })
    .await;
}

fn case_key() -> String {
    process_key("r4case")
}

/// The central database: the tenant prefix, then the tenant key in upper case.
fn case_central() -> String {
    format!("{PREFIX}{}", case_key().to_uppercase())
}

fn case_central_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &case_central()), |_| {})
        .with_services(|app| {
            app.instance(tenants());
        })
        .create()
}

/// **R4-9. MySQL (where `lower_case_table_names` isn't 0: macOS and Windows servers) and SQLite
/// on a case-insensitive file system; database-per-tenant mode.** The central- and
/// template-database protections compare names byte for byte. Where the server or the file
/// system folds case, a central database named `tenancy_test_R4CASE_1` *is* the database of
/// tenant `r4case_1`. Provisioning that tenant writes the marker and runs tenant migrations in
/// the central database and marks it ready, after which the tenant is served from it; and
/// deprovisioning the tenant drops the central database.
///
/// PostgreSQL keeps the case of a quoted name, so the two are different databases there.
#[laravel::test(app = case_central_app)]
async fn r4_9_a_central_database_that_differs_only_in_case_is_not_protected(_app: Application) {
    let Some(url) =
        database_url("r4_9_a_central_database_that_differs_only_in_case_is_not_protected")
    else {
        return;
    };
    let key = case_key();
    with_database(&url, &case_central(), async {
        execute("CREATE TABLE central_marker (id BIGINT PRIMARY KEY)").await;
        with_cleanup(&url, std::slice::from_ref(&key), async {
            let team = Team(key.clone());
            let provisioned = tenants().provision(&team).await;
            let central_has_marker = Box::pin(tenancy::central(support::table_exists(
                "tenant_provisioning",
            )))
            .await;
            let served = Box::pin(tenancy::run(&team, support::table_exists("central_marker")))
                .await
                .unwrap_or(false);
            let deprovisioned = tenants().deprovision(&team).await;
            let (manager, admin) = support::admin_manager(&url);
            let central_survives = manager.exists(&case_central()).await.unwrap();
            if let Some(admin) = admin {
                admin.close().await;
            }
            assert!(
                !central_has_marker && !served && central_survives,
                "provision: {:?}; the central database has the tenant marker: \
                 {central_has_marker}; the tenant is served from the central database: {served}; \
                 deprovision: {:?}; the central database still exists: {central_survives}",
                provisioned.map(|report| report.to_string()),
                deprovisioned.map(|report| report.to_string()),
            );
        })
        .await;
    })
    .await;
}

async fn create_notes(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

async fn half_done(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE second_half (id BIGINT PRIMARY KEY)",
    ))
    .statement()
    .await?;
    Err(laravel::Error::msg(
        "the migration fails part-way on purpose",
    ))
}

fn failing_migrations() -> TenantMigrations {
    TenantMigrations::new()
        .add(
            "2026_12_02_000001_create_notes",
            tenant_migration!(create_notes),
        )
        .add("2026_12_02_000002_half_done", tenant_migration!(half_done))
}

fn lifecycle_app() -> Application {
    support::database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(tenants());
        })
        .create()
}

/// **R4-10. PostgreSQL, MySQL and SQLite; database-per-tenant mode.** "A database with no
/// marker but a `tenant_migrations` table counts as ready." The migrator creates that table
/// before it runs anything, so a database made with the database manager and migrated with the
/// public `TenantMigrations::migrate` is "ready" from the migrator's first statement: while it
/// runs, and after it fails half-way. On MySQL the failed migration has also left its table
/// behind and is recorded as partially applied, and the tenant is still served.
#[laravel::test(app = lifecycle_app)]
async fn r4_10_a_half_migrated_database_without_a_marker_is_served(_app: Application) {
    let Some(url) = database_url("r4_10_a_half_migrated_database_without_a_marker_is_served")
    else {
        return;
    };
    let key = support::unique_key("r4half");
    with_cleanup(&url, std::slice::from_ref(&key), async {
        let database = tenant_database(&key);
        AnyDatabaseManager::from_config()
            .unwrap()
            .create(&database)
            .await
            .unwrap();
        // Created, nothing in it: not ready, as documented.
        let empty = tenancy::run(&Team(key.clone()), async {}).await;
        assert!(empty.is_err(), "an empty database was served");

        let direct = support::direct_connection(&url, &database);
        let migrated = failing_migrations().migrate(&direct).await;
        direct.close().await;
        assert!(migrated.is_err(), "the second migration fails on purpose");

        let entered = tenancy::run(&Team(key.clone()), async {
            (
                support::table_exists("notes").await,
                support::table_exists("second_half").await,
            )
        })
        .await;
        assert!(
            entered
                .as_ref()
                .is_err_and(|error| is(error, |error| matches!(
                    error,
                    TenancyError::TenantNotReady { .. }
                ))),
            "a tenant whose migrations failed half-way was served (notes exists, second_half \
             exists): {entered:?}"
        );
    })
    .await;
}

/// **R4-11. PostgreSQL, MySQL and SQLite; database-per-tenant mode, more than one process.**
/// Readiness is read once, when a process registers the tenant's connection, and cached until
/// eviction. Another process (a queue worker, or `tenants:drop-database` from a shell) that
/// drops the database and creates it again is not seen: this process goes on entering the
/// tenant as ready although the new database has no marker and no tables.
///
/// On SQLite it's worse than "not ready": the pool's open connection still holds the deleted
/// file, so a tenant created again under the same key is shown the previous tenant's rows, and
/// its writes go to a file that no longer has a name.
///
/// The "other process" here is a second database manager used directly, which is exactly what
/// another process's `deprovision` and `provision` do to the server or the directory; this
/// process's registry isn't told, as it wouldn't be.
#[laravel::test(app = lifecycle_app)]
async fn r4_11_a_database_dropped_and_recreated_by_another_process_is_still_served(
    _app: Application,
) {
    let Some(url) =
        database_url("r4_11_a_database_dropped_and_recreated_by_another_process_is_still_served")
    else {
        return;
    };
    let admin_url = url.clone();
    with_tenants(&url, &["r4stale"], |teams| async move {
        let url = admin_url;
        let team = teams[0].clone();
        Box::pin(tenancy::run(&team, async {
            execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)").await;
            execute("INSERT INTO notes VALUES (1, 'the previous tenant''s secret')").await;
        }))
        .await
        .unwrap();

        // Another process deprovisions the tenant, and a signup takes the key again: the new
        // database exists and is empty, with provisioning still to run.
        let database = tenant_database(&team.0);
        let (other_process, admin) = support::admin_manager(&url);
        other_process.drop(&database).await.unwrap();
        other_process.create(&database).await.unwrap();
        if let Some(admin) = admin {
            admin.close().await;
        }

        let enter = || {
            Box::pin(tenancy::run(&team, async {
                read("SELECT body FROM notes WHERE id = 1".to_owned()).await
            }))
        };
        let not_ready = |entered: &laravel::Result<laravel::Result<Option<String>>>| {
            entered.as_ref().is_err_and(|error| {
                is(error, |error| {
                    matches!(error, TenancyError::TenantNotReady { .. })
                })
            })
        };
        let entered = enter().await;
        // Changed in the fix: on SQLite every scope entry checks the file's path and inode, so
        // the first entry is refused. On PostgreSQL and MySQL a registered connection is checked
        // again after `readiness_revalidate_interval` (30 seconds by default) or after a query
        // on it fails. Within the interval the first entry's query fails on the empty database
        // (it can't read the dropped one's rows), and that failure makes the next entry check
        // the database and refuse it. `fixes::r4_11_with_no_interval` checks the first entry is
        // refused when the interval has passed.
        if driver() == TestDriver::Sqlite || !matches!(&entered, Ok(Err(_))) {
            assert!(
                not_ready(&entered),
                "a database with no marker was entered as ready; reading the dropped \
                 database's row gave {entered:?}"
            );
        } else {
            let again = enter().await;
            assert!(
                not_ready(&again),
                "after a failed query, the database with no marker was entered again: {again:?}"
            );
        }
    })
    .await;
}

/// **R4-12. SQLite; database-per-tenant mode.** The tenant file's path is proven to be a
/// regular file inside the directory when the connection is registered. The pool opens it
/// later, each time it needs a connection, by path and following symlinks, with no check. A
/// file swapped for a symlink after registration is opened wherever it points: the tenant
/// reads and writes a database outside `sqlite_directory`. (Both files here are in this test
/// process's own temporary directory.)
#[laravel::test(app = lifecycle_app)]
async fn r4_12_a_symlink_swapped_in_after_registration_is_followed(_app: Application) {
    if driver() != TestDriver::Sqlite {
        return;
    }
    let url = database_url("r4_12_a_symlink_swapped_in_after_registration_is_followed").unwrap();
    with_tenants(&url, &["r4link"], |teams| async move {
        let team = teams[0].clone();
        // Registered and verified; the pool hasn't opened a connection yet.
        tenancy::run(&team, async {}).await.unwrap();

        let outside = fresh_directory("outside").join("victim.sqlite");
        let victim = laravel::db::manager()
            .connect(ConnectionConfig::new(format!(
                "sqlite://{}?mode=rwc",
                outside.display()
            )))
            .unwrap();
        for sql in [
            "CREATE TABLE secrets (body TEXT NOT NULL)",
            "INSERT INTO secrets VALUES ('outside the directory')",
        ] {
            victim.query(sql).statement().await.unwrap();
        }
        victim.close().await;

        let file = support::sqlite_dir().join(format!("{}.sqlite", tenant_database(&team.0)));
        let moved = file.with_extension("moved");
        std::fs::rename(&file, &moved).unwrap();
        std::os::unix::fs::symlink(&outside, &file).unwrap();

        let seen = Box::pin(tenancy::run(&team, async {
            let seen = read("SELECT body FROM secrets".to_owned()).await;
            let wrote =
                run_sql("INSERT INTO secrets VALUES ('written by the tenant')".to_owned()).await;
            (seen, wrote)
        }))
        .await;

        // Put the tenant's own file back, so the helper can drop it.
        std::fs::remove_file(&file).unwrap();
        std::fs::rename(&moved, &file).unwrap();
        assert!(
            !matches!(&seen, Ok((Ok(Some(body)), _)) if body == "outside the directory"),
            "the tenant connection followed a symlink out of the directory: {seen:?}"
        );
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// SQLite paths: attacked and not broken.
// ---------------------------------------------------------------------------------------------

/// Dropping a tenant never deletes or follows anything that isn't that tenant's own regular
/// file: a sidecar or lock file that is a symlink out of the directory stops the drop, and the
/// file it points at is untouched.
#[laravel::test]
async fn sound_sqlite_drop_never_removes_a_file_through_a_sidecar_or_lock_symlink() {
    for suffix in ["-wal", "-shm", "-journal", "-lock", "-lock-journal"] {
        let label = format!("sidecar{}", suffix.replace('-', "_"));
        let directory = fresh_directory(&label);
        let outside = fresh_directory(&format!("{label}_outside")).join("keep.txt");
        std::fs::write(&outside, b"not the tenant's").unwrap();
        let manager = SqliteDatabaseManager::new(&directory)
            .unwrap()
            .restrict_to_prefix(PREFIX)
            .unwrap();
        manager.create("tenancy_test_side").await.unwrap();
        let link = directory.join(format!("tenancy_test_side.sqlite{suffix}"));
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let dropped = manager.drop("tenancy_test_side").await;
        assert!(
            dropped.is_err(),
            "{suffix}: the drop went through a symlink"
        );
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            b"not the tenant's",
            "{suffix}: the file outside the directory changed"
        );
        assert!(
            link.symlink_metadata().is_ok(),
            "{suffix}: the symlink itself was removed"
        );
    }
}

/// On a case-insensitive file system (this machine's), a file whose name differs from a
/// tenant's only in case isn't that tenant's: the manager refuses it rather than open or drop
/// it. On a case-sensitive one the two names are different files and the lower-case one is
/// simply missing.
#[laravel::test]
async fn sound_sqlite_refuses_a_file_that_differs_only_in_case() {
    let directory = fresh_directory("fscase");
    let upper = directory.join("TENANCY_TEST_CASE.sqlite");
    std::fs::write(&upper, b"").unwrap();
    let manager = SqliteDatabaseManager::new(&directory)
        .unwrap()
        .restrict_to_prefix(PREFIX)
        .unwrap();

    let dropped = manager.drop("tenancy_test_case").await;
    let created = manager.create("tenancy_test_case").await;
    let names: Vec<String> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    let folds_case = directory.join("tenancy_test_case.sqlite").exists() && names.len() == 1;
    if folds_case {
        assert!(dropped.is_err(), "dropped another name's file");
        assert!(created.is_err(), "created over another name's file");
        assert!(manager.path("tenancy_test_case").is_err());
    }
    assert!(
        names.contains(&"TENANCY_TEST_CASE.sqlite".to_owned()),
        "the upper-case file is gone: {names:?}"
    );
}

fn encoded_key() -> String {
    process_key("r4enc")
}

fn encoded_central_app() -> Application {
    // The central file, spelled with a percent-escape, a relative segment and a query string.
    let directory = support::sqlite_dir();
    let central = format!(
        "sqlite://{}/./%74enancy_test_{}.sqlite?mode=rwc&cache=private",
        directory.display(),
        encoded_key()
    );
    let url = url_or_unreachable();
    // On other drivers the test returns at once; boot with an ordinary central connection.
    let central = if driver() == TestDriver::Sqlite {
        central
    } else {
        url.clone()
    };
    database_builder_on(&url, &central, |_| {})
        .with_services(|app| {
            app.instance(tenants());
        })
        .create()
}

/// A tenant whose file is the central file is refused however the central URL spells it:
/// percent-escapes, a `./` segment and query parameters all come down to the same stem.
#[laravel::test(app = encoded_central_app)]
async fn sound_sqlite_central_file_is_recognised_through_other_spellings(_app: Application) {
    if driver() != TestDriver::Sqlite {
        return;
    }
    let key = encoded_key();
    // Make the central file exist, as the application's first central query would.
    laravel::db::connection(CENTRAL)
        .unwrap()
        .query("CREATE TABLE IF NOT EXISTS central_marker (id INTEGER PRIMARY KEY)")
        .statement()
        .await
        .unwrap();
    let file = support::sqlite_dir().join(format!("tenancy_test_{key}.sqlite"));
    assert!(file.exists(), "the central file is where the URL says");

    let entered = tenancy::run(&Team(key.clone()), async {}).await;
    assert!(
        entered
            .as_ref()
            .is_err_and(|error| is(error, |error| matches!(
                error,
                TenancyError::TenantIsCentral { .. }
            ))),
        "{entered:?}"
    );
    let provisioned = tenants().provision(&Team(key.clone())).await;
    assert!(
        provisioned
            .as_ref()
            .is_err_and(|error| is(error, |error| matches!(
                error,
                TenancyError::ProtectedDatabase { .. }
            ))),
        "{provisioned:?}"
    );
    let deprovisioned = tenants().deprovision(&Team(key)).await;
    assert!(deprovisioned.is_err(), "{deprovisioned:?}");
    assert!(file.exists(), "the central file was dropped");
    laravel::db::manager().disconnect(CENTRAL);
    let _ = std::fs::remove_file(&file);
}

/// **R4-13. PostgreSQL, MySQL and SQLite; database-per-tenant mode.** `Tenants::provision`
/// treats a database that already exists as its own: "database exists; nothing to migrate",
/// success. For a tenant that is new (a signup that took a key whose previous owner's row was
/// deleted while its database was left behind, the orphan `tenants:drop-database --orphan`
/// exists for), that hands the previous tenant's database, already marked ready, to the new
/// one. The example's `signup` route does exactly this and reports success.
#[laravel::test(app = lifecycle_app)]
async fn r4_13_provisioning_a_new_tenant_adopts_an_orphaned_database(_app: Application) {
    let Some(url) = database_url("r4_13_provisioning_a_new_tenant_adopts_an_orphaned_database")
    else {
        return;
    };
    let key = support::unique_key("r4orphan");
    with_cleanup(&url, std::slice::from_ref(&key), async {
        // The first owner of the key.
        let first = tenants().provision(&Team(key.clone())).await.unwrap();
        assert!(first.created);
        Box::pin(tenancy::run(&Team(key.clone()), async {
            execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)").await;
            execute("INSERT INTO notes VALUES (1, 'the previous owner''s secret')").await;
        }))
        .await
        .unwrap();
        // Its row is deleted and its database isn't dropped. Then someone signs up with the
        // same key: insert the row, provision.
        let second = tenants().provision(&Team(key.clone())).await;
        let inherited = Box::pin(tenancy::run(&Team(key.clone()), async {
            read("SELECT body FROM notes WHERE id = 1".to_owned()).await
        }))
        .await;
        assert!(
            second.is_err() || !matches!(&inherited, Ok(Ok(Some(_)))),
            "the signup's provision said `{}` and the new tenant reads {inherited:?}",
            second.map_or_default(|report| report.to_string())
        );
    })
    .await;
}

fn held_migrations() -> TenantMigrations {
    TenantMigrations::new().add(
        "2026_12_02_000001_create_notes",
        tenant_migration!(create_notes),
    )
}

/// **R4-16. MySQL; database-per-tenant mode.** `GET_LOCK` names are shared by the whole server,
/// and the migrator's lock name is a fixed function of the tenant's database name. Code running
/// as tenant A can take tenant B's migration lock on A's own connection. The migrator waits for
/// it with no timeout, so B's migrations (and `Tenants::provision`, and the `ProvisionTenant`
/// job) hang for as long as A's session lives.
///
/// PostgreSQL advisory locks belong to a database, and the SQLite lock is a file beside the
/// tenant's; neither can be taken from another tenant's connection through SQL alone.
fn lock_app() -> Application {
    // Changed in the fix: the wait for the lock is finite and configurable
    // (`migration_lock_timeout`, 30 seconds by default); shorter here than the test's three.
    support::database_builder(&url_or_unreachable(), |config| {
        config.migration_lock_timeout = std::time::Duration::from_secs(1);
    })
    .with_services(|app| {
        app.instance(tenants());
    })
    .create()
}

#[laravel::test(app = lock_app)]
async fn r4_16_one_tenant_can_hold_another_tenants_migration_lock(_app: Application) {
    let Some(url) = database_url("r4_16_one_tenant_can_hold_another_tenants_migration_lock") else {
        return;
    };
    with_tenants(&url, &["r4locka", "r4lockb"], |teams| async move {
        let (a, b) = (teams[0].clone(), teams[1].clone());
        let other = tenant_database(&b.0);
        let taken = Box::pin(tenancy::run(&a, async move {
            match driver() {
                TestDriver::MySql => read(format!(
                    "SELECT CAST(GET_LOCK(CONCAT('tenancy_migrate:', LEFT(SHA2('{other}', 256), 40)), 0) AS CHAR)"
                ))
                .await,
                // The same lock key, which here is A's own database's lock, not B's.
                TestDriver::Postgres => read(format!(
                    "SELECT pg_advisory_lock({})::text",
                    laravel_rust_tenancy::migrations::LOCK_KEY
                ))
                .await,
                // There's no lock function; the lock is B's `-lock` file.
                TestDriver::Sqlite => Ok(None),
            }
        }))
        .await
        .unwrap();

        let migrated = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            Box::pin(tenancy::run(&b, async {
                held_migrations()
                    .migrate(&laravel::db::default_connection()?)
                    .await
            })),
        )
        .await;
        // End tenant A's sessions, which releases whatever they hold.
        laravel::db::manager().disconnect(&format!("tenant_{}", a.0));
        assert!(
            migrated.is_ok(),
            "tenant A took a lock ({taken:?}) and tenant B's migrations were still waiting for \
             it after three seconds"
        );
        // On MySQL, B's migrations failed with a clear error rather than run without the lock.
        if driver() == TestDriver::MySql {
            let migrated = migrated.unwrap();
            assert!(
                migrated.as_ref().is_ok_and(|inner| inner.as_ref().is_err_and(|error| is(
                    error,
                    |error| matches!(error, TenancyError::MigrationLockTimeout { .. })
                ))),
                "{migrated:?}"
            );
        }
    })
    .await;
}

fn not_ready_app() -> Application {
    use laravel::routing::Router;
    use laravel_rust_tenancy::middleware::InitializeTenancy;
    use laravel_rust_tenancy::resolvers::HeaderResolver;

    support::database_builder(&url_or_unreachable(), |config| {
        // The most permissive setting: an unknown tenant is served centrally.
        config.unresolved = laravel_rust_tenancy::Unresolved::Central;
    })
    .with_services(|app| {
        app.instance(tenants());
        app.instance(held_migrations());
    })
    .with_routing(|routing, _config| {
        routing.routes(|route: &mut Router| {
            route
                .middleware(InitializeTenancy::new(
                    HeaderResolver::new(),
                    find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) }),
                ))
                .group(|route| {
                    route.get("/db", || async {
                        format!(
                            "{}|{:?}",
                            support::current_database().await,
                            tenancy::current_key()
                        )
                    });
                });
        });
    })
    .create()
}

/// Attacked and not broken, on every driver: a tenant that isn't ready is refused before any
/// scope is entered, even when unknown tenants are configured to fall through to the central
/// application. The request gets the not-ready status, the tenant's console commands report
/// the failure, `tenancy::run` and `TenantEntry::run` return the error without running the
/// body, and nothing runs on the central database in the tenant's name. Checked for a database
/// that doesn't exist, one that is empty, and one whose marker says `provisioning`.
#[laravel::test(app = not_ready_app)]
async fn sound_a_tenant_that_is_not_ready_never_falls_through_to_central(app: Application) {
    use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _};

    let Some(url) = database_url("sound_a_tenant_that_is_not_ready_never_falls_through_to_central")
    else {
        return;
    };
    let key = support::unique_key("r4notready");
    with_cleanup(&url, std::slice::from_ref(&key), async {
        let team = Team(key.clone());
        let database = tenant_database(&key);
        let check = |stage: &'static str| {
            let (app, team, key) = (app.clone(), team.clone(), key.clone());
            async move {
                let response = app.get("/db").header("x-tenant", &key).await;
                assert_eq!(
                    response.status().as_u16(),
                    503,
                    "{stage}: {}",
                    response.text()
                );

                let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let flag = std::sync::Arc::clone(&ran);
                let entered = tenancy::run(&team, async move {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                })
                .await;
                assert!(
                    entered
                        .as_ref()
                        .is_err_and(|error| is(error, |error| matches!(
                            error,
                            TenancyError::TenantNotReady { .. }
                        ))),
                    "{stage}: {entered:?}"
                );
                let entry = tenants()
                    .find(&TenantKey::parse(&key).unwrap())
                    .await
                    .unwrap()
                    .unwrap();
                let flag = std::sync::Arc::clone(&ran);
                let through_entry = entry
                    .run(async move {
                        flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    })
                    .await;
                assert!(through_entry.is_err(), "{stage}: the entry ran");
                assert!(
                    !ran.load(std::sync::atomic::Ordering::SeqCst),
                    "{stage}: the body ran"
                );
                app.command(&format!("tenants:migrate:status --tenant={key}"))
                    .await
                    .assert_exit_code(1);
            }
        };

        check("no database").await;

        AnyDatabaseManager::from_config()
            .unwrap()
            .create(&database)
            .await
            .unwrap();
        check("an empty database").await;

        // The marker says `provisioning`: what a crash during migration leaves.
        let direct = support::direct_connection(&url, &database);
        laravel_rust_tenancy::provisioning::mark_ready(&direct)
            .await
            .unwrap();
        direct
            .query("UPDATE tenant_provisioning SET status = 'provisioning' WHERE id = 1")
            .statement()
            .await
            .unwrap();
        direct.close().await;
        check("a marker that says provisioning").await;

        // And once provisioned, it's served from its own database. (Its database exists, so
        // provisioning resumes rather than creates; see R4-13.)
        tenants()
            .resume_provisioning(&team, laravel_rust_tenancy::provisioning::IfReady::Refuse)
            .await
            .unwrap();
        let response = app.get("/db").header("x-tenant", &key).await;
        assert_eq!(
            (response.status().as_u16(), response.text()),
            (200, format!("{database}|Some({key:?})"))
        );
    })
    .await;
}

#[cfg(feature = "default-tenant")]
mod default_tenant_model {
    use laravel::testing::MakesConsoleRequests as _;
    use laravel_rust_tenancy::default_tenant::{self, TenantDomain, TenantRecord, TenantRecords};

    use super::*;

    fn central(label: &str) -> String {
        format!("{PREFIX}{}", process_key(&format!("r4_dt_{label}")))
    }

    fn app(label: &'static str) -> Application {
        let url = url_or_unreachable();
        database_builder_on(&url, &with_database_name(&url, &central(label)), |config| {
            config.mode = Mode::SingleDatabase;
            config.central_domains = vec!["app.example.test".into()];
        })
        .with_migrations(default_tenant::migrations())
        .with_migrations(default_tenant::domain_migrations())
        .with_services(|app| {
            app.instance(Tenants::new(TenantRecords));
        })
        .create()
    }

    fn order_app() -> Application {
        app("order")
    }

    /// **R4-14. PostgreSQL (with a linguistic collation such as `en_US.UTF-8`, this server's
    /// default) and MySQL (its default collation); both modes.** The finder `tenant_finder!`
    /// generates pages with `key > $after ORDER BY key` in the column's collation, and the package
    /// checks each page is ascending in byte order. Keys may hold `-` and `_`, which those
    /// collations order the other way round from their bytes, so two valid keys that differ
    /// there make every walk fail with `ChunkOutOfOrder`: `tenants:migrate`, `tenants:list` and
    /// `tenants:create-database` stop working for the whole application. It fails closed (no
    /// tenant is skipped silently), so it's an availability bug, which anyone who can choose a
    /// key at signup can trigger. SQLite compares bytes by default and passes.
    #[laravel::test(app = order_app)]
    #[ignore = "R4-14: fails on PostgreSQL (en_US.UTF-8) and MySQL; passes on SQLite"]
    async fn r4_14_the_generated_finder_walks_keys_in_the_databases_collation(app: Application) {
        let Some(url) =
            database_url("r4_14_the_generated_finder_walks_keys_in_the_databases_collation")
        else {
            return;
        };
        with_database(&url, &central("order"), async {
            app.command("migrate").await.assert_successful();
            for key in ["r4ord-x", "r4ord_x", "r4ordax"] {
                TenantRecord::register(key, key).await.unwrap();
            }
            for size in [1, 2, 100] {
                let tenants = Tenants::new(TenantRecords);
                let mut walk = tenants.walk(std::num::NonZeroUsize::new(size).unwrap());
                let mut keys = Vec::new();
                loop {
                    match walk.next_chunk().await {
                        Ok(Some(chunk)) => {
                            keys.extend(chunk.iter().map(|tenant| tenant.key().to_string()));
                        }
                        Ok(None) => break,
                        Err(error) => panic!(
                            "walking three valid keys {size} at a time failed after {keys:?}: {error}"
                        ),
                    }
                }
                keys.sort();
                assert_eq!(keys, ["r4ord-x", "r4ord_x", "r4ordax"], "chunks of {size}");
            }
        })
        .await;
    }

    fn domain_app() -> Application {
        app("domain")
    }

    /// **R4-15. PostgreSQL, MySQL and SQLite; both modes, `default-tenant` feature.**
    /// `TenantDomain::attach` stores any host for any tenant, a configured central domain
    /// included, and `find_domain` then resolves the central host to that tenant. Routes behind
    /// `InitializeTenancy` with `DomainResolver` (login, password reset, anything shared with the
    /// central site) then run as that tenant when reached on the central domain.
    #[laravel::test(app = domain_app)]
    #[ignore = "R4-15: fails on PostgreSQL, MySQL and SQLite"]
    async fn r4_15_a_tenant_can_claim_a_central_domain(app: Application) {
        let Some(url) = database_url("r4_15_a_tenant_can_claim_a_central_domain") else {
            return;
        };
        with_database(&url, &central("domain"), async {
            app.command("migrate").await.assert_successful();
            TenantRecord::register("r4claim", "Claimer").await.unwrap();
            let attached = TenantDomain::attach("APP.Example.test:443", "r4claim").await;
            let resolved = default_tenant::find_domain("app.example.test".to_owned())
                .await
                .unwrap();
            assert!(
                attached.is_err() && resolved.is_none(),
                "a central domain was attached to a tenant (attach ok: {}), and resolves to \
                 {resolved:?}",
                attached.is_ok()
            );
        })
        .await;
    }

    fn sound_domain_app() -> Application {
        app("sound_domain")
    }

    /// Attacked and not broken: a domain is stored and looked up in one normal form, can belong
    /// to one tenant only, needs an existing tenant, and goes when its tenant's row goes.
    #[laravel::test(app = sound_domain_app)]
    async fn sound_tenant_domains_are_unique_normalised_and_follow_their_tenant(app: Application) {
        let Some(url) =
            database_url("sound_tenant_domains_are_unique_normalised_and_follow_their_tenant")
        else {
            return;
        };
        with_database(&url, &central("sound_domain"), async {
            app.command("migrate").await.assert_successful();
            TenantRecord::register("r4one", "One").await.unwrap();
            TenantRecord::register("r4two", "Two").await.unwrap();
            // A second tenant can't register the same key.
            assert!(TenantRecord::register("r4one", "Again").await.is_err());

            TenantDomain::attach("Shop.Example.TEST.:8443", "r4one")
                .await
                .unwrap();
            // The same host in any spelling is taken.
            for spelling in [
                "shop.example.test",
                "SHOP.EXAMPLE.TEST",
                "shop.example.test.",
                "shop.example.test:80",
            ] {
                assert!(
                    TenantDomain::attach(spelling, "r4two").await.is_err(),
                    "{spelling} was attached twice"
                );
            }
            // A domain needs a tenant row.
            assert!(
                TenantDomain::attach("ghost.example.test", "r4ghost")
                    .await
                    .is_err()
            );

            let find = |host: &str| default_tenant::find_domain(host.to_owned());
            assert_eq!(
                find("SHOP.example.test:443").await.unwrap().as_deref(),
                Some("r4one")
            );
            assert_eq!(
                find("shop.example.test.").await.unwrap().as_deref(),
                Some("r4one")
            );
            for other in [
                "xshop.example.test",
                "shop.example.test.evil.test",
                "shop.example.test..",
                "shop.example.test:x",
                "xn--shop.example.test",
                "",
            ] {
                assert_eq!(find(other).await.unwrap(), None, "{other:?}");
            }

            // Deleting the tenant's row removes its domains.
            laravel::db::default_connection()
                .unwrap()
                .query("DELETE FROM tenants WHERE name = 'One'")
                .statement()
                .await
                .unwrap();
            assert_eq!(find("shop.example.test").await.unwrap(), None);
        })
        .await;
    }
}
