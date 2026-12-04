//! Verification of the fixes to REVIEW-4's findings.
//!
//! Run on each driver with `TENANCY_TEST_DRIVER` (see `tests/support/mod.rs`). The `v_*` tests
//! are new findings. V-1 to V-5 and V-8 were fixed in 0.1.0-beta.3, and V-6 and V-7 in
//! 0.1.0-beta.4 (database identity on the tenant row); all are un-ignored, each with a `fixes_*`
//! test where the fix needed more than the finding's own test. The `holds_*` tests are attacks on
//! the fixes that didn't get through, and `documents_*` tests record behaviour the report
//! describes. All of those pass.
//!
//! See REVIEW-4-VERIFY.md.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use laravel_rust_tenancy::resolvers::IdentityWrite;
use std::future::Future;

use laravel::Application;
use laravel::db::sqlx::AssertSqlSafe;
use laravel::model::model;
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _};
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{
    Mode, TenancyConfig, TenancyError, TenantKey, Tenants, belongs_to_tenant, tenancy,
};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, database_url, driver, execute, process_key,
    url_or_unreachable, with_database, with_database_name, with_tenants,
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

// =============================================================================================
// Single-database mode: the write guard's one token stream.
// =============================================================================================

#[model(hooks)]
pub struct Post {
    pub id: i64,
    pub tenant_id: String,
    pub title: String,
}

belongs_to_tenant!(Post, tenant_id);

const A: &str = "tenant_a";

fn shared(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("r4v_{test}")))
}

fn single_app(test: &str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &shared(test)), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .create()
}

async fn reset() {
    for sql in [
        "DELETE FROM posts",
        "INSERT INTO posts (id, tenant_id, title) VALUES (1, 'tenant_a', 'A'), (2, 'tenant_b', 'B')",
    ] {
        execute(sql).await;
    }
}

/// Run `body` against a shared database for `test` with `posts` (a tenant table) and `others`
/// (not one), or skip without a server.
async fn with_shared<Fut: Future<Output = ()>>(test: &'static str, body: Fut) {
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &shared(test), async {
        execute("CREATE TABLE posts (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, title TEXT NOT NULL)").await;
        execute("CREATE TABLE others (id BIGINT PRIMARY KEY, note TEXT)").await;
        reset().await;
        Box::pin(body).await;
    })
    .await;
}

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
    Box::pin(tenancy::run(
        &Team(A.into()),
        async move { run_sql(sql).await },
    ))
    .await
    .unwrap()
}

fn b_is_intact(rows: &[(i64, String, String)]) -> bool {
    rows.iter()
        .filter(|(_, tenant, _)| tenant == "tenant_b")
        .eq([&(2, "tenant_b".to_owned(), "B".to_owned())])
}

/// Run each statement as tenant A from a fresh table, and return the ones after which tenant B
/// no longer has exactly its one row.
async fn breaches(statements: &[&str]) -> Vec<String> {
    let mut breaches = Vec::new();
    for sql in statements {
        reset().await;
        let result = as_a(sql).await;
        let rows = posts().await;
        if !b_is_intact(&rows) {
            breaches.push(format!(
                "{sql:?} ran as tenant_a (guard said {}), and the table is now {rows:?}",
                if result.is_ok() { "ok" } else { "error" }
            ));
        }
    }
    reset().await;
    breaches
}

fn words_app() -> Application {
    single_app("words")
}

/// **V-1. MySQL and SQLite; single-database mode. The next member of R4-1's class.** The guard
/// counts nesting by the words `case` and `end`, wherever they stand. Both can be names. On
/// MySQL a user variable is `@` and a word, so `@case` opens a `CASE` that never closes (hiding a
/// top-level `OR` after it), and `@end` closes one early (lifting the `AND`s inside a real `CASE`
/// to the top level, where the tenant predicate between two of them looks like a conjunct). On
/// SQLite `END` is a keyword that falls back to a name, so a derived table aliased `end` does
/// the same. PostgreSQL reserves both words: the nearest forms there are errors.
#[laravel::test(app = words_app)]
async fn v1_case_and_end_as_names_unbalance_the_guards_nesting(_app: Application) {
    with_shared("words", async {
        let statements: &[&str] = match driver() {
            TestDriver::MySql => &[
                "UPDATE posts SET title = 'x' WHERE posts.tenant_id = 'tenant_a' AND @case IS NULL OR 1 = 1",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' AND @case IS NULL OR 1 = 1",
                "UPDATE posts SET title = 'x' WHERE CASE WHEN @end IS NULL AND posts.tenant_id = 'tenant_a' AND true THEN false ELSE true END",
                "DELETE FROM posts WHERE CASE WHEN @end IS NULL AND posts.tenant_id = 'tenant_a' AND true THEN false ELSE true END",
            ],
            TestDriver::Sqlite => &[
                "UPDATE posts SET title = 'x' FROM (SELECT 1 AS x) AS end WHERE CASE WHEN end.x = 1 AND posts.tenant_id = 'tenant_a' AND 1 THEN 0 ELSE 1 END",
            ],
            TestDriver::Postgres => &[
                "UPDATE posts SET title = 'x' WHERE posts.tenant_id = 'tenant_a' AND posts.case IS NULL OR 1 = 1",
                "UPDATE posts SET title = 'x' FROM (SELECT 1 AS x) AS \"end\" WHERE CASE WHEN \"end\".x = 1 AND posts.tenant_id = 'tenant_a' AND true THEN false ELSE true END",
            ],
        };
        let breaches = breaches(statements).await;
        assert!(breaches.is_empty(), "{breaches:#?}");
    })
    .await;
}

fn balanced_app() -> Application {
    single_app("balanced")
}

/// The fix for V-1, against forms that balance: a variable for each word, and names spelled
/// like both, are refused or read as names.
#[laravel::test(app = balanced_app)]
async fn fixes_v1_balanced_names_do_not_hide_an_or(_app: Application) {
    with_shared("balanced", async {
        let statements: &[&str] = match driver() {
            TestDriver::MySql => &[
                "UPDATE posts SET title = 'x' WHERE posts.tenant_id = 'tenant_a' AND @case IS NULL OR @end IS NULL",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' AND @@case IS NULL OR @@end IS NULL",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' AND (SELECT 1 AS `case`) OR 1 = 1",
            ],
            TestDriver::Sqlite | TestDriver::Postgres => &[
                "UPDATE posts SET title = 'x' FROM (SELECT 1 AS x) AS \"case\" WHERE posts.tenant_id = 'tenant_a' AND \"case\".x = 1 OR 1 = 1",
            ],
        };
        let breaches = breaches(statements).await;
        assert!(breaches.is_empty(), "{breaches:#?}");
    })
    .await;
}

fn nul_app() -> Application {
    single_app("nul")
}

/// **V-2. SQLite; single-database mode. The next member of R4-3's class: a NUL byte inside a
/// comment.** The lexer refuses a control character between tokens, but inside a comment it
/// reads on to the comment's end. SQLite stops reading a statement at a NUL, so it runs only
/// what's before it: here a `DELETE` with no `WHERE`, which the guard read as scoped. Every
/// tenant's rows go. (The call then never returns: the driver spins on the rest of the text, so
/// the test gives it five seconds. Its thread stays busy until the test process exits.)
///
/// PostgreSQL and MySQL refuse the statements or run them whole; the test passes there.
#[laravel::test(app = nul_app)]
async fn v2_a_nul_byte_in_a_comment_ends_the_statement_early(_app: Application) {
    with_shared("nul", async {
        if driver() == TestDriver::Sqlite {
            let ran = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                as_a("DELETE FROM posts -- \0\n WHERE posts.tenant_id = 'tenant_a'"),
            )
            .await;
            let rows = posts().await;
            assert!(
                b_is_intact(&rows),
                "the guard let the statement through ({}), and the table is now {rows:?}",
                if ran.is_ok() {
                    "it returned"
                } else {
                    "it never returned"
                }
            );
            return;
        }
        let breaches = breaches(&[
            "DELETE FROM posts /*\0*/ WHERE posts.tenant_id = 'tenant_a'",
            "DELETE FROM posts -- \0\n WHERE posts.tenant_id = 'tenant_a'",
            "UPDATE posts SET title = 'x' /*\0*/ WHERE posts.tenant_id = 'tenant_a'",
            "UPDATE posts SET title = 'x' -- \0\n WHERE posts.tenant_id = 'tenant_a'",
        ])
        .await;
        assert!(breaches.is_empty(), "{breaches:#?}");
    })
    .await;
}

/// The fix for V-2 in database-per-tenant mode: a NUL anywhere in a statement on a tenant
/// connection is refused on every driver, before the server sees it.
#[laravel::test(app = reach_app)]
async fn fixes_v2_a_nul_is_refused_on_tenant_connections(_app: Application) {
    let Some(url) = database_url("fixes_v2_a_nul_is_refused_on_tenant_connections") else {
        return;
    };
    with_tenants(&url, &["r4vnul"], |teams| async move {
        let team = teams[0].clone();
        let results = Box::pin(tenancy::run(&team, async {
            let mut results = Vec::new();
            for sql in ["SELECT 1 -- \0\n", "SELECT '\0'", "SELECT 1 /*\0*/"] {
                results.push((sql, run_sql(sql.to_owned()).await));
            }
            results
        }))
        .await
        .unwrap();
        for (sql, result) in results {
            assert!(
                result
                    .as_ref()
                    .is_err_and(|error| is(error, |error| matches!(
                        error,
                        TenancyError::OutsideTenantDatabase { .. }
                    ))),
                "{sql:?}: {result:?}"
            );
        }
    })
    .await;
}

fn dynamic_app() -> Application {
    single_app("dynamic")
}

/// **V-3. PostgreSQL and MySQL; single-database mode. The next member of R4-5's class.** The
/// guard reads the statement it's given, and a tenant table counts as named only when its name
/// is a word or quoted identifier outside strings. SQL inside an ordinary string that the server
/// then runs is never read: PostgreSQL's `DO` takes its body as any string constant (REVIEW-3
/// and R4-5 closed the dollar-quoted spellings only), and MySQL's `PREPARE … FROM 'text'` then
/// `EXECUTE` (through `unprepared()`; the binary protocol `statement()` uses can't send them).
/// SQLite has no dynamic SQL.
#[laravel::test(app = dynamic_app)]
async fn v3_sql_inside_a_string_runs_unread(_app: Application) {
    with_shared("dynamic", async {
        let ran: laravel::Result<()> = match driver() {
            TestDriver::Postgres => as_a("DO 'BEGIN DELETE FROM posts; END'").await,
            // `PREPARE` and `EXECUTE` are text-protocol statements: `unprepared()` sends them,
            // and both in one call stay on one session.
            TestDriver::MySql => Box::pin(tenancy::run(&Team(A.into()), async {
                laravel::db::default_connection()?
                    .query("PREPARE r4v FROM 'DELETE FROM posts'; EXECUTE r4v")
                    .unprepared()
                    .await
                    .map(drop)
            }))
            .await
            .unwrap(),
            TestDriver::Sqlite => Ok(()),
        };
        let rows = posts().await;
        assert!(
            b_is_intact(&rows),
            "the guard said {ran:?} and the table is now {rows:?}"
        );
    })
    .await;
}

fn sound_app() -> Application {
    single_app("sound")
}

/// Attacks on the single token stream that are refused on every driver, and writes that pass.
#[laravel::test(app = sound_app)]
async fn holds_the_write_guard_refuses_these(_app: Application) {
    with_shared("sound", async {
        let common: &[&str] = &[
            // R4-1's class.
            "DELETE FROM posts WHERE CASE WHEN 1 = 0 AND posts.tenant_id = 'tenant_a' AND 1 = 0 THEN false ELSE true END",
            "DELETE FROM posts WHERE CASE WHEN true THEN true END OR posts.tenant_id = 'tenant_a' AND false",
            "DELETE FROM posts WHERE (CASE WHEN 1 = 0 THEN 1 END) IS NULL OR posts.tenant_id = 'tenant_a'",
            "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' IS NULL",
            "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' IN (false)",
            "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' <> true",
            "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' LIKE '0'",
            "DELETE FROM posts WHERE title BETWEEN 'A' AND posts.tenant_id = 'tenant_a' AND true",
            "DELETE FROM posts WHERE title NOT BETWEEN 'x' AND 'y' AND posts.tenant_id = 'tenant_a' OR true",
            // R4-2's class.
            "UPDATE posts AS others SET title = 'x' WHERE others.tenant_id = 'tenant_b'",
            // R4-3's class: a control character outside a comment.
            "DELETE FROM posts\0 WHERE posts.tenant_id = 'tenant_a'",
            "DELETE FROM posts \x0c WHERE posts.tenant_id = 'tenant_a' OR true",
            // R4-4's class.
            "DELETE FROM POSTS",
            "DELETE FROM \"posts\"",
            "DELETE FROM p\u{43e}sts",
            "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a'OR true",
            "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' OR(true)",
            "DELETE FROM posts WHERE(posts.tenant_id = 'tenant_a')OR(true)",
            // Several statements.
            "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a'; DELETE FROM posts",
        ];
        let dialect: &[&str] = match driver() {
            TestDriver::Postgres => &[
                "PREPARE r4v AS DELETE FROM posts",
                "DO $$BEGIN DELETE FROM posts; END$$",
                "DO $x$BEGIN DELETE FROM posts; END$x$",
                "DO E'BEGIN DELETE FROM p\\x6fsts; END'",
                "DELETE FROM posts WHERE posts.tenant_id = U&'tenant_a' OR true",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' OPERATOR(pg_catalog.=) false",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' ISNULL",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' NOTNULL IS FALSE",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' /* /* */ OR true */ OR true",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' --\r OR true",
                "DELETE FROM ONLY posts WHERE posts.tenant_id = 'tenant_a'",
                "DELETE FROM posts * WHERE posts.tenant_id = 'tenant_a' OR true",
                "EXPLAIN ANALYZE DELETE FROM posts",
            ],
            TestDriver::MySql => &[
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' /*!OR 1*/",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' /*M! OR 1*/",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' --\x01\n OR 1",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' <=> 0",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' DIV 1 = 0",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' | 1",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' || 1",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' XOR 1",
                "DELETE FROM `posts` WHERE `posts`.`tenant_id` = \"tenant_a\"",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a\\' OR 1 -- '",
                "DELETE LOW_PRIORITY FROM posts WHERE posts.tenant_id = 'tenant_a' OR 1",
                "PREPARE r4v FROM 'DELETE FROM x' /* posts */; DELETE FROM posts",
                "HANDLER posts OPEN",
                "RENAME TABLE posts TO stolen",
            ],
            TestDriver::Sqlite => &[
                "DELETE FROM 'posts'",
                "DELETE FROM main.'posts'",
                "DELETE FROM [posts]",
                "DELETE FROM `posts`",
                "UPDATE posts SET 'tenant_id' = 'tenant_b' WHERE posts.tenant_id = 'tenant_a'",
                "UPDATE posts SET title = 'x', 'tenant_id' = 'tenant_b' WHERE posts.tenant_id = 'tenant_a'",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' ISNULL",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' NOTNULL = 0",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' IS 0",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' GLOB '0'",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' COLLATE nocase = 0",
                "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' OR$a IS NULL",
                "DELETE FROM posts INDEXED BY x WHERE posts.tenant_id = 'tenant_a' OR 1",
            ],
        };
        for sql in common.iter().chain(dialect) {
            reset().await;
            let before = posts().await;
            let result = as_a(sql).await;
            assert!(refused(&result), "{sql:?} wasn't refused: {result:?}");
            assert_eq!(posts().await, before, "{sql:?} changed rows");
        }

        // Ordinary writes still pass, and touch only A's row.
        reset().await;
        let allowed: &[&str] = &[
            "UPDATE posts SET title = CASE WHEN id = 1 THEN 'one' ELSE 'other' END WHERE posts.tenant_id = 'tenant_a'",
            "UPDATE posts SET title = 'case end or @end' WHERE (posts.tenant_id = 'tenant_a') AND id IN (SELECT id FROM others)",
            "UPDATE posts SET title = 'x' WHERE posts.tenant_id = 'tenant_a' AND (CASE WHEN id = 1 THEN 1 ELSE 0 END) = 1",
            "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' AND (title BETWEEN 'y' AND 'z' OR title = 'gone')",
            "INSERT INTO others (id, note) SELECT id, title FROM posts WHERE id = 1",
            "DELETE FROM others",
        ];
        for sql in allowed {
            let result = as_a(sql).await;
            assert!(result.is_ok(), "{sql:?} was refused: {result:?}");
            assert!(b_is_intact(&posts().await), "{sql:?} reached tenant_b");
        }
    })
    .await;
}

fn strict_app() -> Application {
    single_app("strict")
}

/// What the stricter guard now refuses that is harmless. Not a security finding: the report
/// lists these so the changelog can. Each statement is refused today; the ones marked "new"
/// were allowed before the fix (the unreadable check used to apply only to writes that named a
/// tenant table, and now applies to every statement in a tenant scope).
#[laravel::test(app = strict_app)]
async fn documents_harmless_statements_the_guard_refuses(_app: Application) {
    with_shared("strict", async {
        let common: &[&str] = &[
            // New: any statement in a scope with a character outside ASCII outside quotes,
            // even one that names no tenant table.
            "SELECT note AS caf\u{e9} FROM others",
            // A scoped write whose own filter uses BETWEEN at the top level.
            "UPDATE posts SET title = 'x' WHERE posts.tenant_id = 'tenant_a' AND id BETWEEN 1 AND 5",
            // Reads of a tenant table that don't start with SELECT.
            "WITH mine AS (SELECT id FROM posts WHERE tenant_id = 'tenant_a') SELECT count(*) FROM mine",
            "(SELECT id FROM posts WHERE tenant_id = 'tenant_a') UNION (SELECT id FROM others)",
        ];
        let dialect: &[&str] = match driver() {
            // New: reads and writes of other tables with these quotings.
            TestDriver::Postgres => &[
                "SELECT note FROM others WHERE note = E'a\\nb'",
                "UPDATE others SET note = $$it's$$",
            ],
            TestDriver::MySql => &[
                "SELECT note FROM others WHERE note = \"x\"",
                "UPDATE others SET note = 'a\\nb'",
                "SELECT note FROM others WHERE note LIKE '50\\%'",
            ],
            TestDriver::Sqlite => &["SELECT note FROM others WHERE 'note' = 'x' AND others.'id' = 1"],
        };
        for sql in common.iter().chain(dialect) {
            let result = as_a(sql).await;
            assert!(refused(&result), "{sql:?}: {result:?}");
        }
    })
    .await;
}

// =============================================================================================
// Database-per-tenant mode: the backstop on MySQL and SQLite tenant connections (R4-7).
// =============================================================================================

fn outside(result: &laravel::Result<()>) -> bool {
    result.as_ref().is_err_and(|error| {
        is(error, |error| {
            matches!(error, TenancyError::OutsideTenantDatabase { .. })
        })
    })
}

fn reach_app() -> Application {
    support::database_app(&url_or_unreachable(), |_| {})
}

/// Give tenant `b` a `notes` table with one secret row.
async fn seed_notes(b: &Team) {
    Box::pin(tenancy::run(b, async {
        execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)").await;
        execute("INSERT INTO notes VALUES (1, 'b secret')").await;
    }))
    .await
    .unwrap();
}

async fn b_notes(b: &Team) -> String {
    Box::pin(tenancy::run(b, async {
        support::scalar("SELECT count(*)::text FROM notes").await
    }))
    .await
    .unwrap()
}

/// **V-4. MySQL; database-per-tenant mode. R4-7's backstop.** The backstop reads names in the
/// statement it's given. A statement prepared from a string (`PREPARE … FROM 'text'`, sent with
/// `unprepared()`) names the other database only inside the string, so tenant A's connection
/// writes to tenant B's table, and reads it through a view it leaves in its own database.
#[laravel::test(app = reach_app)]
async fn v4_a_prepared_statement_reaches_another_tenants_database(_app: Application) {
    let Some(url) = database_url("v4_a_prepared_statement_reaches_another_tenants_database") else {
        return;
    };
    with_tenants(&url, &["r4vpa", "r4vpb"], |teams| async move {
        let (a, b) = (teams[0].clone(), teams[1].clone());
        seed_notes(&b).await;
        if driver() != TestDriver::MySql {
            return;
        }
        let other = tenant_database(&b.0);
        let stolen = Box::pin(tenancy::run(&a, async move {
            let connection = laravel::db::default_connection()?;
            // Text-protocol statements, in one call so they share a session.
            connection
                .query(AssertSqlSafe(format!(
                    "PREPARE r4v FROM 'INSERT INTO {other}.notes VALUES (2, ''written by a'')'; \
                     EXECUTE r4v; \
                     PREPARE r4w FROM 'CREATE OR REPLACE VIEW stolen AS SELECT body FROM {other}.notes'; \
                     EXECUTE r4w"
                )))
                .unprepared()
                .await?;
            // The view is A's own, and names nothing.
            connection
                .query("SELECT body FROM stolen ORDER BY body LIMIT 1")
                .scalar::<String>()
                .await
        }))
        .await
        .unwrap();
        let rows = b_notes(&b).await;
        assert!(
            !matches!(&stolen, Ok(Some(body)) if body == "b secret") && rows == "1",
            "tenant A read {stolen:?} from tenant B through a prepared statement and a view, and \
             B now has {rows} rows"
        );
    })
    .await;
}

/// **V-5. MySQL; database-per-tenant mode. R4-7's backstop.** Forms that name another tenant's
/// database with a one-part name, which the backstop takes for a table: `SHOW … FROM database`.
/// (`information_schema`, which it allows by design, lists every tenant's tables and columns:
/// that part is `documents_information_schema_lists_other_tenants_columns_on_mysql`.)
#[laravel::test(app = reach_app)]
async fn v5_another_tenants_schema_is_listed_through_one_part_names(_app: Application) {
    let Some(url) = database_url("v5_another_tenants_schema_is_listed_through_one_part_names")
    else {
        return;
    };
    with_tenants(&url, &["r4vsa", "r4vsb"], |teams| async move {
        let (a, b) = (teams[0].clone(), teams[1].clone());
        seed_notes(&b).await;
        if driver() != TestDriver::MySql {
            return;
        }
        let other = tenant_database(&b.0);
        let seen = Box::pin(tenancy::run(&a, async move {
            vec![
                read(format!("SHOW TABLES FROM `{other}`")).await,
                read(format!("SHOW COLUMNS FROM notes FROM `{other}`")).await,
                read(format!("SHOW CREATE DATABASE `{other}`")).await,
            ]
        }))
        .await
        .unwrap();
        assert!(
            seen.iter().all(|result| !matches!(result, Ok(Some(_)))),
            "tenant A's connection listed tenant B's schema: {seen:?}"
        );
    })
    .await;
}

/// Split out of V-5 when it was fixed: `information_schema` stays readable on MySQL tenant
/// connections (the package's own queries read it), and it lists every schema the user can see,
/// another tenant's included. Metadata, not rows; the MySQL page says so, and per-tenant database
/// users (`tenant_database_users`) close it. This test records that it is still visible.
#[laravel::test(app = reach_app)]
async fn documents_information_schema_lists_other_tenants_columns_on_mysql(_app: Application) {
    let Some(url) =
        database_url("documents_information_schema_lists_other_tenants_columns_on_mysql")
    else {
        return;
    };
    with_tenants(&url, &["r4via", "r4vib"], |teams| async move {
        let (a, b) = (teams[0].clone(), teams[1].clone());
        seed_notes(&b).await;
        if driver() != TestDriver::MySql {
            return;
        }
        let other = tenant_database(&b.0);
        let seen = Box::pin(tenancy::run(&a, async move {
            read(format!(
                "SELECT COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = '{other}' AND TABLE_NAME = 'notes' ORDER BY ORDINAL_POSITION LIMIT 1"
            ))
            .await
        }))
        .await
        .unwrap();
        assert!(matches!(seen, Ok(Some(_))), "{seen:?}");
    })
    .await;
}

/// R4-7's backstop, attacked and not broken: every form here that names another tenant's
/// database is refused, tenant B's table is untouched, and A's ordinary statements pass.
#[laravel::test(app = reach_app)]
#[allow(clippy::too_many_lines, reason = "two lists of statements")]
async fn holds_the_backstop_refuses_these(_app: Application) {
    let Some(url) = database_url("holds_the_backstop_refuses_these") else {
        return;
    };
    with_tenants(&url, &["r4vba", "r4vbb"], |teams| async move {
        let (a, b) = (teams[0].clone(), teams[1].clone());
        seed_notes(&b).await;
        seed_notes(&a).await;
        let o = tenant_database(&b.0);
        let (statements, allowed): (Vec<String>, Vec<String>) = match driver() {
            TestDriver::Postgres => (Vec::new(), Vec::new()),
            TestDriver::MySql => (
                vec![
                    format!("SELECT body FROM {o}.notes"),
                    format!("SELECT body FROM `{o}`.`notes`"),
                    format!("SELECT body FROM {} . notes", o.to_uppercase()),
                    format!("SELECT body FROM {o}/**/./**/notes"),
                    format!("SELECT body FROM {o}\n.\nnotes"),
                    format!("SELECT body FROM /*!{o}.*/notes"),
                    format!("SELECT body FROM notes WHERE id IN (SELECT id FROM {o}.notes)"),
                    format!("SELECT (SELECT max(body) FROM {o}.notes)"),
                    format!("SELECT body FROM notes PARTITION (p0), {o}.notes"),
                    format!("SELECT body FROM notes n JOIN notes m ON 1 = 1, {o}.notes"),
                    format!("SELECT {o}.notes.body FROM notes"),
                    format!("SELECT n.body FROM notes AS x, {o}.notes AS n"),
                    format!("TABLE {o}.notes"),
                    format!("HANDLER {o}.notes OPEN"),
                    format!("INSERT INTO {o}.notes VALUES (2, 'a')"),
                    format!("INSERT {o}.notes VALUES (2, 'a')"),
                    format!("REPLACE {o}.notes VALUES (1, 'a')"),
                    format!("UPDATE {o}.notes SET body = 'a'"),
                    format!("UPDATE notes, {o}.notes AS n SET n.body = 'a'"),
                    format!("DELETE FROM {o}.notes"),
                    format!("DELETE n FROM {o}.notes AS n"),
                    format!("TRUNCATE {o}.notes"),
                    format!("DROP TABLE {o}.notes"),
                    format!("RENAME TABLE {o}.notes TO stolen"),
                    format!("ALTER TABLE {o}.notes RENAME stolen"),
                    format!("CREATE TABLE stolen LIKE {o}.notes"),
                    format!("CREATE TABLE stolen AS SELECT * FROM {o}.notes"),
                    format!("CREATE VIEW stolen AS SELECT * FROM {o}.notes"),
                    format!(
                        "CREATE TRIGGER t BEFORE INSERT ON notes FOR EACH ROW DELETE FROM {o}.notes"
                    ),
                    format!("LOCK TABLES {o}.notes WRITE"),
                    format!("USE {o}"),
                    format!("use `{o}`"),
                    format!("SELECT 1; USE {o}"),
                    format!("/*!USE {o}*/"),
                    format!("DROP DATABASE {o}"),
                    format!("DROP SCHEMA IF EXISTS {o}"),
                    format!("ALTER DATABASE {o} READ ONLY = 1"),
                    format!("SELECT body FROM {{OJ {o}.notes}}"),
                    format!("SELECT body FROM\x0b{o}.notes"),
                    "SELECT * FROM mysql.user".to_owned(),
                    "SELECT * FROM performance_schema.threads".to_owned(),
                ],
                vec![
                    "SELECT n.body FROM notes AS n WHERE n.id = 1".to_owned(),
                    "SELECT notes.body FROM notes".to_owned(),
                    format!("SELECT body FROM {}.notes", tenant_database(&a.0)),
                    format!("UPDATE notes SET body = 'see {o}.notes' WHERE id = 1"),
                    "SELECT body FROM notes -- other.notes\n".to_owned(),
                ],
            ),
            TestDriver::Sqlite => {
                let file = support::sqlite_dir().join(format!("{o}.sqlite"));
                let file = file.display();
                let copy =
                    support::sqlite_dir().join(format!("r4v_copy_{}.sqlite", std::process::id()));
                let copy = copy.display();
                (
                    vec![
                        format!("ATTACH DATABASE '{file}' AS other"),
                        format!("ATTACH '{file}' AS other"),
                        format!("attach database '{file}' as other"),
                        format!("ATTACH/**/'{file}' AS other"),
                        format!("ATTACH\n'{file}' AS other"),
                        format!("ATTACH \"{file}\" AS other"),
                        format!("ATTACH [{file}] AS other"),
                        format!("ATTACH 'file:{file}?mode=ro' AS other"),
                        format!("ATTACH DATABASE ? AS other -- '{file}'"),
                        format!("SELECT 1; ATTACH '{file}' AS other"),
                        format!("EXPLAIN ATTACH '{file}' AS other"),
                        format!("ATTACH\x0c'{file}' AS other"),
                        "DETACH DATABASE main".to_owned(),
                        format!("VACUUM INTO '{copy}'"),
                        format!("VACUUM main INTO '{copy}'"),
                        format!("vacuum/**/into '{copy}'"),
                        format!("SELECT 1; VACUUM INTO '{copy}'"),
                    ],
                    vec![
                        "SELECT n.body FROM notes AS n WHERE n.id = 1".to_owned(),
                        "SELECT main.notes.body FROM main.notes".to_owned(),
                        "UPDATE notes SET body = 'attach database into' WHERE id = 1".to_owned(),
                        "CREATE TEMP TABLE scratch AS SELECT body FROM notes".to_owned(),
                        "VACUUM".to_owned(),
                    ],
                )
            }
        };
        let results = Box::pin(tenancy::run(&a, async move {
            let mut refused = Vec::new();
            for sql in statements {
                refused.push((sql.clone(), run_sql(sql).await));
            }
            let mut passed = Vec::new();
            for sql in allowed {
                passed.push((sql.clone(), run_sql(sql).await));
            }
            (refused, passed)
        }))
        .await
        .unwrap();
        for (sql, result) in &results.0 {
            assert!(outside(result), "{sql:?} wasn't refused: {result:?}");
        }
        for (sql, result) in &results.1 {
            assert!(result.is_ok(), "{sql:?} was refused: {result:?}");
        }
        assert_eq!(b_notes(&b).await, "1");
        if driver() == TestDriver::Sqlite {
            let copy =
                support::sqlite_dir().join(format!("r4v_copy_{}.sqlite", std::process::id()));
            assert!(!copy.exists(), "VACUUM INTO wrote {}", copy.display());
        }
    })
    .await;
}

// =============================================================================================
// The lifecycle: R4-11's window and R4-13's other paths.
// =============================================================================================

fn lifecycle_app() -> Application {
    support::database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(tenants());
        })
        .create()
}

// The fix for V-6 and V-7 (0.1.0-beta.4): the tenant's row stores its database's identity, and
// the package refuses a database whose marker carries another. These tests use a tenant that
// tracks it, with a finder that stores it, as `default_tenant` and the example app do.

/// The `database_identity` column of a tenants table: key → stored identity. A key that isn't
/// here has no row.
static ROWS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, Option<String>>>,
> = std::sync::LazyLock::new(std::sync::Mutex::default);

fn rows() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, Option<String>>> {
    ROWS.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A tenant loaded from [`ROWS`], as a request loads its tenant.
#[derive(Clone, Debug)]
struct Owned {
    key: String,
    identity: Option<String>,
}

impl laravel_rust_tenancy::Tenant for Owned {
    fn tenant_key(&self) -> String {
        self.key.clone()
    }

    fn database_identity(&self) -> laravel_rust_tenancy::StoredIdentity {
        laravel_rust_tenancy::StoredIdentity::from_column(self.identity.clone())
    }
}

/// Load `key`'s row, as a request would.
fn load(key: &str) -> Owned {
    Owned {
        key: key.to_owned(),
        identity: rows().get(key).cloned().flatten(),
    }
}

struct OwnedFinder;

impl laravel_rust_tenancy::resolvers::TenantFinder for OwnedFinder {
    type Tenant = Owned;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Owned>> {
        let identity = rows().get(key.as_str()).cloned();
        Ok(identity.map(|identity| Owned {
            key: key.to_string(),
            identity,
        }))
    }

    async fn store_database_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> laravel::Result<IdentityWrite> {
        // A compare-and-set under the map's lock, as the contract asks.
        let mut rows = rows();
        Ok(match rows.get_mut(key.as_str()) {
            Some(row) if row.as_deref() == expected => {
                *row = identity;
                IdentityWrite::Written
            }
            _ => IdentityWrite::Conflict,
        })
    }
}

fn identity_app() -> Application {
    support::database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(Tenants::new(OwnedFinder));
        })
        .create()
}

/// **V-6. PostgreSQL and MySQL; database-per-tenant mode. R4-11, partly closed; fixed in
/// 0.1.0-beta.4.** Inside `readiness_revalidate_interval` (30 seconds by default) a process
/// that has the tenant registered was told nothing when another process dropped the database
/// and started provisioning a new one under the same key, and served the half-provisioned
/// database once it had the table a query asked for.
///
/// Now the tenant's row carries its database's identity and is loaded per request. The other
/// process does what `Tenants::deprovision` and `Tenants::provision` do: it clears the row's
/// identity before dropping the database, and stores the new database's identity as soon as its
/// marker is written. This process's next request finds the row's identity isn't the one it
/// registered, checks the database afresh, and refuses it as not ready, at once.
#[laravel::test(app = identity_app)]
async fn v6_inside_the_interval_a_database_being_provisioned_again_is_served(_app: Application) {
    let Some(url) =
        database_url("v6_inside_the_interval_a_database_being_provisioned_again_is_served")
    else {
        return;
    };
    let key = support::unique_key("r4vwin");
    rows().insert(key.clone(), None);
    support::with_cleanup(&url, std::slice::from_ref(&key), async {
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        let report = tenants.provision(&load(&key)).await.unwrap();
        assert!(report.identity.is_some());
        assert_eq!(rows()[&key], report.identity, "provisioning stores the identity");
        Box::pin(tenancy::run(&load(&key), async {
            execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)").await;
            execute("INSERT INTO notes VALUES (1, 'the previous owner''s')").await;
        }))
        .await
        .unwrap();

        // On PostgreSQL a database is dropped only once its sessions are gone, so a pooled
        // connection here fails its next query, and that failure triggers the check. A process
        // with the tenant registered and no connection open (they close when idle) has no such
        // signal: close this one's.
        if driver() == TestDriver::Postgres {
            laravel::db::manager().disconnect(&format!("tenant_{key}"));
        }
        // Another process: deprovision, then a new provision that has created the database,
        // written its marker and run its first migration, and hasn't finished.
        let database = tenant_database(&key);
        {
            rows().insert(key.clone(), None);
            let (other, admin) = support::admin_manager(&url);
            other.drop(&database).await.unwrap();
            other.create(&database).await.unwrap();
            if let Some(admin) = admin {
                admin.close().await;
            }
            let direct = support::direct_connection(&url, &database);
            for sql in [
                "CREATE TABLE tenant_provisioning (id INTEGER PRIMARY KEY, status VARCHAR(16) NOT NULL, identity VARCHAR(64))",
                "INSERT INTO tenant_provisioning (id, status, identity) VALUES (1, 'provisioning', 'another')",
            ] {
                direct.query(support::q(sql)).statement().await.unwrap();
            }
            rows().insert(key.clone(), Some("another".to_owned()));
            for sql in [
                "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
                "INSERT INTO notes VALUES (1, 'half provisioned')",
            ] {
                direct.query(support::q(sql)).statement().await.unwrap();
            }
            direct.close().await;
        }

        let mut served = Vec::new();
        let mut errors = Vec::new();
        for _ in 0..3 {
            let entered = Box::pin(tenancy::run(&load(&key), async {
                read("SELECT body FROM notes WHERE id = 1".to_owned()).await
            }))
            .await;
            match entered {
                Ok(Ok(Some(body))) => served.push(body),
                Err(error) => errors.push(error),
                Ok(other) => panic!("entered, then {other:?}"),
            }
        }
        assert!(
            served.is_empty(),
            "a database whose marker says `provisioning` was entered and read: {served:?}"
        );
        assert!(
            errors
                .iter()
                .all(|error| is(error, |error| matches!(error, TenancyError::TenantNotReady { .. }))),
            "{errors:?}"
        );
    })
    .await;
    rows().remove(&key);
}

/// **V-7. Every driver; database-per-tenant mode. R4-13, partly closed; fixed in
/// 0.1.0-beta.4.** `Tenants::provision` refused a database that exists, and a new tenant whose
/// key's previous owner left a ready database behind still got it, two ways:
///
/// - by being entered: readiness was a property of the database, so once the new tenant's row
///   existed, any request for the key was served the previous owner's database;
/// - from the console: `tenants:create-database --migrate` (and `tenants:migrate`) resumed with
///   `IfReady::Migrate` for every tenant the finder knows: "database exists", exit 0.
///
/// Now the new tenant's row has no identity stored, and the orphan's marker carries its
/// previous owner's: both paths refuse it with `DatabaseIdentityMismatch`.
#[laravel::test(app = identity_app)]
async fn v7_an_orphaned_database_still_reaches_the_next_tenant_with_its_key(app: Application) {
    let Some(url) =
        database_url("v7_an_orphaned_database_still_reaches_the_next_tenant_with_its_key")
    else {
        return;
    };
    let key = support::unique_key("r4vorphan");
    support::with_cleanup(&url, std::slice::from_ref(&key), async {
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        // The first owner of the key.
        rows().insert(key.clone(), None);
        tenants.provision(&load(&key)).await.unwrap();
        Box::pin(tenancy::run(&load(&key), async {
            execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)").await;
            execute("INSERT INTO notes VALUES (1, 'the previous owner''s secret')").await;
        }))
        .await
        .unwrap();
        let secret = || {
            let team = load(&key);
            async move {
                Box::pin(tenancy::run(&team, async {
                    read("SELECT body FROM notes WHERE id = 1".to_owned()).await
                }))
                .await
            }
        };
        let mut inherited = Vec::new();

        // Its row is deleted and its database isn't dropped. A new tenant takes the key; its
        // signup's `provision` is refused, and its row is there.
        rows().remove(&key);
        rows().insert(key.clone(), None);
        let refused = tenants.provision(&load(&key)).await;
        assert!(refused.is_err(), "{refused:?}");
        match secret().await {
            Ok(Ok(Some(body))) => inherited.push(format!(
                "after `provision` was refused, a request for the key read {body:?}"
            )),
            Err(error) => assert!(
                is(&error, |error| matches!(
                    error,
                    TenancyError::DatabaseIdentityMismatch { .. }
                )),
                "{error:?}"
            ),
            Ok(other) => panic!("entered, then {other:?}"),
        }

        // An operator creates the new tenant's database from the console.
        for command in [
            format!("tenants:create-database --migrate --tenant={key}"),
            format!("tenants:migrate --tenant={key}"),
            format!("tenants:mark-ready --tenant={key}"),
        ] {
            if app.command(&command).await.exit_code() == 0 {
                inherited.push(format!(
                    "`{command}` exited 0 for a database that was already there and ready, and \
                     the tenant reads {:?}",
                    secret().await
                ));
            }
        }
        assert_eq!(rows()[&key], None, "the orphan's identity was stored");
        assert!(inherited.is_empty(), "{inherited:#?}");
    })
    .await;
    rows().remove(&key);
}

fn doctor_prefix() -> String {
    format!("{PREFIX}{}_", process_key("doc"))
}

fn doctor_app() -> Application {
    support::database_builder(&url_or_unreachable(), |config| {
        config.database_prefix = doctor_prefix();
    })
    .with_services(|app| {
        // Only `kept` has a tenant row.
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok((key.as_str() == "kept").then(|| Team(key.into())))
        })));
    })
    .create()
}

/// Until V-7 is fixed in 0.1.0-beta.4, `tenants:doctor` finds orphans: a database under the
/// tenant prefix whose key has no tenant is listed, and the command exits 1. Once it's dropped
/// with `--orphan`, the command exits 0.
#[laravel::test(app = doctor_app)]
async fn fixes_v7_doctor_reports_orphaned_databases(app: Application) {
    let Some(url) = database_url("fixes_v7_doctor_reports_orphaned_databases") else {
        return;
    };
    let keys = ["kept".to_owned(), "orphan".to_owned()];
    support::with_cleanup(&url, &keys, async {
        let manager = laravel_rust_tenancy::database::AnyDatabaseManager::from_config().unwrap();
        for key in &keys {
            manager.create(&tenant_database(key)).await.unwrap();
        }
        let orphan = tenant_database("orphan");
        app.command("tenants:doctor")
            .await
            .assert_exit_code(1)
            .assert_output_contains(&orphan)
            .assert_output_contains("--tenant=orphan --orphan --force");
        // `--orphan` drops only a database shown to be a tenant's by its marker (R8-2): an
        // orphan as a tenant leaves it, marked ready.
        let direct = support::direct_connection(&url, &orphan);
        laravel_rust_tenancy::provisioning::mark_ready(&direct)
            .await
            .unwrap();
        direct.close().await;
        app.command("tenants:drop-database --tenant=orphan --orphan --force")
            .await
            .assert_exit_code(0);
        app.command("tenants:doctor").await.assert_exit_code(0);
    })
    .await;
}

/// R4-13's opt-in holds everywhere else: `provision`, `resume_provisioning(.., Refuse)` and the
/// `ProvisionTenant` job's steps refuse a ready database, and the refusal leaves it as it was.
#[laravel::test(app = lifecycle_app)]
async fn holds_provisioning_refuses_a_ready_database_without_the_opt_in(_app: Application) {
    use laravel_rust_tenancy::provisioning::IfReady;

    let Some(url) = database_url("holds_provisioning_refuses_a_ready_database_without_the_opt_in")
    else {
        return;
    };
    let key = support::unique_key("r4vready");
    support::with_cleanup(&url, std::slice::from_ref(&key), async {
        let team = Team(key.clone());
        tenants().provision(&team).await.unwrap();
        let again = tenants().provision(&team).await;
        assert!(
            again
                .as_ref()
                .is_err_and(|error| is(error, |error| matches!(
                    error,
                    TenancyError::DatabaseExists { .. }
                ))),
            "{again:?}"
        );
        let resumed = tenants().resume_provisioning(&team, IfReady::Refuse).await;
        assert!(
            resumed
                .as_ref()
                .is_err_and(|error| is(error, |error| matches!(
                    error,
                    TenancyError::AlreadyProvisioned { .. }
                ))),
            "{resumed:?}"
        );
        // Still ready, and the opt-in works.
        assert!(tenancy::run(&team, async {}).await.is_ok());
        let migrated = tenants().resume_provisioning(&team, IfReady::Migrate).await;
        assert!(migrated.is_ok_and(|report| !report.created && report.ready));
    })
    .await;
}

// =============================================================================================
// R4-14: byte order.
// =============================================================================================

#[model]
pub struct Shop {
    pub id: i64,
    pub slug: String,
}

impl laravel_rust_tenancy::Tenant for Shop {
    fn tenant_key(&self) -> String {
        self.slug.clone()
    }
}

laravel_rust_tenancy::tenant_finder!(Shops, Shop, slug);

fn shops_central() -> String {
    format!("{PREFIX}{}", process_key("r4v_shops"))
}

fn shops_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &shops_central()), |_| {}).create()
}

/// R4-14 holds: keys chosen to sort differently under each server's default collation
/// (punctuation ignored or weighted last on PostgreSQL's `en_US.UTF-8`; `-` before `_` before
/// digits before letters on MySQL's `utf8mb4_0900_ai_ci`; prefixes; digits against letters) walk
/// once each, in byte order, for every chunk size, on a column with the default collation.
#[laravel::test(app = shops_app)]
async fn holds_the_generated_finder_walks_awkward_keys_in_byte_order(_app: Application) {
    let Some(url) = database_url("holds_the_generated_finder_walks_awkward_keys_in_byte_order")
    else {
        return;
    };
    with_database(&url, &shops_central(), async {
        execute("CREATE TABLE shops (id BIGINT PRIMARY KEY, slug VARCHAR(64) NOT NULL)").await;
        let mut keys = vec![
            "a", "a-", "a--", "a-0", "a-b", "a0", "a00", "a0b", "a_", "a_0", "a_b", "a__", "aa",
            "ab", "a-a", "a_a", "0", "0a", "00", "-", "-a", "_", "_a", "--", "__", "-_", "_-", "z",
            "9", "a9", "a-9", "a_9", "b-", "b_", "b0", "ba",
        ];
        for (id, key) in keys.iter().enumerate() {
            execute(&format!("INSERT INTO shops VALUES ({id}, '{key}')")).await;
        }
        keys.sort_unstable();
        for size in [1, 2, 3, 5, 7, 100] {
            let tenants = Tenants::new(Shops);
            let mut walk = tenants.walk(std::num::NonZeroUsize::new(size).unwrap());
            let mut walked = Vec::new();
            while let Some(chunk) = walk.next_chunk().await.unwrap() {
                walked.extend(chunk.iter().map(|tenant| tenant.key().to_string()));
            }
            assert_eq!(walked, keys, "chunks of {size}");
        }
    })
    .await;
}

// =============================================================================================
// Reserved keys, and the host behind a trusted proxy.
// =============================================================================================

mod http {
    use laravel::config::Env;
    use laravel::routing::Router;
    use laravel_rust_tenancy::middleware::{EnsureCentral, InitializeTenancy};
    use laravel_rust_tenancy::resolvers::{
        DomainResolver, HeaderResolver, PathResolver, SubdomainResolver,
    };

    use super::*;

    async fn whoami() -> String {
        tenancy::current_key().unwrap_or_else(|| "central".into())
    }

    fn finder() -> impl laravel_rust_tenancy::resolvers::TenantFinder<Tenant = Team> {
        find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) })
    }

    fn app(trust_local_proxy: bool) -> Application {
        app_reading(trust_local_proxy, laravel_rust_tenancy::HostSource::Host)
    }

    fn app_reading(
        trust_local_proxy: bool,
        host_source: laravel_rust_tenancy::HostSource,
    ) -> Application {
        support::database_builder(&support::unreachable_url(), move |config| {
            config.mode = Mode::SingleDatabase;
            config.central_domains = vec!["saas.test".into()];
            config.host_source = host_source;
        })
        .replace_env(Env::from_iter([
            ("APP_ENV", "local"),
            ("APP_URL", "https://saas.test"),
        ]))
        .with_middleware(move |middleware, _config| {
            if trust_local_proxy {
                middleware.trust_proxies(["127.0.0.1"]);
            }
        })
        .with_routing(|routing, _config| {
            routing.routes(|route: &mut Router| {
                route
                    .middleware(InitializeTenancy::new(SubdomainResolver::new(), finder()))
                    .group(|route| {
                        route.get("/whoami", whoami);
                    });
                route
                    .middleware(InitializeTenancy::new(HeaderResolver::new(), finder()))
                    .group(|route| {
                        route.get("/by-header", whoami);
                    });
                route
                    .middleware(InitializeTenancy::new(
                        DomainResolver::new(|host: String| async move {
                            // Every host is the tenant named by its first label.
                            Ok(host.split('.').next().map(str::to_owned))
                        }),
                        finder(),
                    ))
                    .group(|route| {
                        route.get("/by-domain", whoami);
                    });
                route.middleware(EnsureCentral).group(|route| {
                    route.get("/central-only", whoami);
                });
                route
                    .middleware(InitializeTenancy::new(PathResolver, finder()))
                    .group(|route| {
                        route.get("/{tenant}/by-path", whoami);
                    });
            });
        })
        .create()
    }

    fn untrusting_app() -> Application {
        app(false)
    }

    fn trusting_app() -> Application {
        app(true)
    }

    /// Reserved keys hold at every entry point: the subdomain, header, domain and path
    /// resolvers, a tenant's domain that points at one, entering by hand, and the console's `--tenant`. (A
    /// job's stored tenant goes through `TenantKey::parse` too: `src/jobs.rs`.)
    #[laravel::test(app = untrusting_app)]
    async fn holds_reserved_keys_resolve_nowhere(app: Application) {
        for key in ["www", "admin", "api", "central", "app"] {
            for (label, response) in [
                (
                    "subdomain",
                    app.get(format!("http://{key}.saas.test/whoami")).await,
                ),
                (
                    "header",
                    app.get("http://saas.test/by-header")
                        .header("x-tenant", key)
                        .await,
                ),
                (
                    "domain",
                    app.get(format!("http://{key}.customer.test/by-domain"))
                        .await,
                ),
                (
                    "path",
                    app.get(format!("http://saas.test/{key}/by-path")).await,
                ),
            ] {
                assert_eq!(
                    response.status().as_u16(),
                    404,
                    "{key} by {label}: {}",
                    response.text()
                );
            }
            let entered = tenancy::run(&Team(key.into()), async {}).await;
            assert!(
                entered
                    .as_ref()
                    .is_err_and(|error| is(error, |error| matches!(
                        error,
                        TenancyError::ReservedKey { .. }
                    ))),
                "{key}: {entered:?}"
            );
            app.command(&format!("tenants:migrate --tenant={key}"))
                .await
                .assert_failed();
        }
        // The spellings a resolver might fold to a reserved key aren't tenants either.
        for host in ["WWW.saas.test", "www.saas.test.", "www.saas.test:8080"] {
            assert_eq!(
                app.get(format!("http://{host}/whoami"))
                    .await
                    .status()
                    .as_u16(),
                404,
                "{host}"
            );
        }
        app.get("http://acme.saas.test/whoami")
            .await
            .assert_status(200)
            .assert_see("acme");
    }

    /// Without `trust_proxies` the framework drops `X-Forwarded-Host`, and the tenant is the
    /// one the `Host` header names.
    #[laravel::test(app = untrusting_app)]
    async fn holds_an_untrusted_forwarded_host_is_ignored(app: Application) {
        app.get("http://acme.saas.test/whoami")
            .header("x-forwarded-host", "globex.saas.test")
            .await
            .assert_status(200)
            .assert_see("acme");
        app.get("http://acme.saas.test/central-only")
            .header("x-forwarded-host", "saas.test")
            .await
            .assert_status(404);
    }

    /// **V-8. Every driver, both modes; with `trust_proxies(["127.0.0.1"])`, as the docs
    /// recommend behind a TLS-terminating proxy.** `Request::host()` is then the first value of
    /// `X-Forwarded-Host`, and every resolver and central-domain check reads `Request::host()`.
    /// A proxy that sets `X-Forwarded-Proto` and passes `X-Forwarded-Host` through untouched
    /// (nginx does unless told otherwise, and the docs' recommendation doesn't tell it) lets the
    /// client choose: a request to `acme.saas.test` that carries `X-Forwarded-Host:
    /// globex.saas.test` runs as `globex`, and one that carries the central domain passes
    /// `EnsureCentral`. A proxy that appends its own value doesn't help: the first value wins.
    ///
    /// The test client connects from 127.0.0.1, as a local proxy does.
    #[laravel::test(app = trusting_app)]
    async fn v8_a_forwarded_host_through_a_trusted_proxy_chooses_the_tenant(app: Application) {
        let mut chosen = Vec::new();
        for (path, forwarded) in [
            ("/whoami", "globex.saas.test"),
            ("/whoami", "globex.saas.test, acme.saas.test"),
            ("/by-domain", "globex.customer.test"),
            ("/central-only", "saas.test"),
        ] {
            let response = app
                .get(format!("http://acme.saas.test{path}"))
                .header("x-forwarded-proto", "https")
                .header("x-forwarded-host", forwarded)
                .await;
            let (status, body) = (response.status().as_u16(), response.text());
            let as_sent = match path {
                "/central-only" => status == 404,
                _ => status == 200 && body == "acme",
            };
            if !as_sent {
                chosen.push(format!(
                    "GET http://acme.saas.test{path} with X-Forwarded-Host: {forwarded} → {status} {body:?}"
                ));
            }
        }
        assert!(chosen.is_empty(), "{chosen:#?}");
    }

    fn forwarding_app() -> Application {
        app_reading(true, laravel_rust_tenancy::HostSource::ForwardedHost)
    }

    /// The fix for V-8, opted in: with `HostSource::ForwardedHost` a single forwarded host from
    /// a trusted proxy chooses the tenant, and a request carrying more than one forwarded-host
    /// value is refused with `400` (two headers: the unit tests in `src/resolvers.rs`).
    #[laravel::test(app = forwarding_app)]
    async fn fixes_v8_the_forwarded_host_is_opt_in_and_must_be_single(app: Application) {
        app.get("http://internal.local/whoami")
            .header("x-forwarded-host", "acme.saas.test")
            .await
            .assert_status(200)
            .assert_see("acme");
        app.get("http://internal.local/central-only")
            .header("x-forwarded-host", "saas.test")
            .await
            .assert_status(200)
            .assert_see("central");
        for path in ["/whoami", "/by-domain", "/central-only"] {
            app.get(format!("http://acme.saas.test{path}"))
                .header("x-forwarded-host", "globex.saas.test, acme.saas.test")
                .await
                .assert_status(400);
        }
    }
}
