//! PostgreSQL row-level security for tenants that share one database.
//!
//! In [`Mode::SingleDatabase`], the package adds the tenant to the queries it makes, and refuses
//! writes it can't see the tenant in. A query it didn't make, such as a raw `SELECT` or a plain
//! `Post::query()`, still reads every tenant's rows. With row-level security the **server** adds
//! the tenant, to every statement: a query that forgets it finds the current tenant's rows, and
//! with no tenant it finds none.
//!
//! # Setting it up
//!
//! 1. Protect each tenant table in a migration, with [`protect`], or [`protect_child`] for a table
//!    without a tenant column:
//!
//!    ```
//!    use laravel::db::Transaction;
//!    use laravel_rust_tenancy::rls;
//!
//!    pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
//!        rls::protect(tx, "posts", "tenant_id").await?;
//!        rls::protect_child(tx, "comments", "post_id", "posts", "id").await
//!    }
//!    ```
//! 2. Turn on [`TenancyConfig::row_level_security`], after the migration has run.
//!
//! # How it works
//!
//! Each tenant gets a connection of its own to the shared database, whose sessions start with the
//! tenant's key in the setting [`SETTING`]. The policies compare the tenant column with it. Inside
//! a scope that connection is the default one; [`tenancy::central`](crate::tenancy::central) goes
//! back to the application's.
//!
//! The first time a tenant is entered, the package checks that the role it logs in as is subject
//! to row-level security (not a superuser, and without `BYPASSRLS`) and that every table declared
//! with [`belongs_to_tenant!`](crate::belongs_to_tenant), or listed in
//! [`TenancyConfig::tenant_tables`], has its policies. Until both hold, no tenant is entered:
//! [`TenancyError::RowLevelSecurity`] says what's missing. List the tables without a tenant column
//! in `tenant_tables`, so they're checked too: `tenants:doctor` warns of a table that refers to a
//! protected one and has no policies.
//!
//! # Central code
//!
//! **Central code finds no rows in a protected table**, and can't add any: the setting isn't set
//! there, and the policies hold for the tables' owner too. Work on every tenant's rows goes through
//! [`Tenants::run_each`](crate::Tenants::run_each). For reports across tenants, and migrations that
//! change rows, have the application's default connection log in as a role with `BYPASSRLS`, and
//! name one that logs in as an ordinary role in [`TenancyConfig::row_connection`] for tenants.
//!
//! # What it doesn't cover
//!
//! - **SQL an attacker writes.** Whoever can run any statement can change the setting. The package
//!   refuses statements that name it in a tenant's scope, as a backstop, not a boundary. For a
//!   boundary against a tenant's own SQL, give each tenant a database.
//! - **A pooler in transaction mode** (`PgBouncer`'s `pool_mode = transaction`) hands a session from
//!   one client to another with its settings. Use session mode, or connect directly.
//! - `TRUNCATE`, which policies don't apply to, and foreign keys and unique constraints, which see
//!   every tenant's rows: include the tenant column in both.
//! - A partition named directly: policies on a partitioned table hold for queries on it, not for
//!   those that name one of its partitions. Protect each partition too.
//! - Materialized views, and functions marked `SECURITY DEFINER` or views whose owner is a role
//!   that bypasses row-level security.
//! - A transaction opened before entering a tenant is on another connection: the tenant's queries
//!   don't see what it hasn't committed.

use laravel::db::{AssertSqlSafe, Connection, Driver, Transaction};

use crate::config::with_config;
use crate::connections::TenantConnections;
use crate::{Mode, TenancyConfig, TenancyError, TenantKey};

/// The PostgreSQL setting that holds the current tenant's key on a tenant's connection.
pub const SETTING: &str = "tenancy.tenant_key";

/// The policy that lets the tenant's rows through, and the one that lets no others through
/// whatever policies are added later: PostgreSQL shows a row when any permissive policy does and
/// every restrictive one does.
const POLICIES: [(&str, &str); 2] = [
    ("tenancy_rows", "PERMISSIVE"),
    ("tenancy_rows_only", "RESTRICTIVE"),
];

fn refusal(reason: impl Into<String>) -> laravel::Error {
    TenancyError::RowLevelSecurity {
        reason: reason.into(),
    }
    .into_error()
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `posts` or `schema.posts`, quoted.
fn quote_table(table: &str) -> String {
    table.split('.').map(quote).collect::<Vec<_>>().join(".")
}

fn require_postgres(tx: &Transaction<'_>) -> laravel::Result<()> {
    if tx.driver() == Driver::Postgres {
        Ok(())
    } else {
        Err(refusal(format!(
            "only PostgreSQL has it, and this migration runs on {}. Call this only when \
             `tx.driver()` is `Driver::Postgres`, for an application that also runs on others",
            tx.driver()
        )))
    }
}

/// Keep `table`'s rows to the tenant named in `column`: turn row-level security on, for the
/// table's owner too, and add the policies. Call it in the migration that creates the table, or in
/// a later one. Calling it again replaces the policies.
///
/// The names may hold any characters, and `table` a schema (`app.posts`).
///
/// # Errors
///
/// [`TenancyError::RowLevelSecurity`] on another driver, or when the table has no such column or
/// its collation counts different keys as equal, and the statements' errors.
pub async fn protect(tx: &mut Transaction<'_>, table: &str, column: &str) -> laravel::Result<()> {
    require_postgres(tx)?;
    let found = tx
        .query(
            "SELECT format_type(a.atttypid, NULL) AS type, \
             (t.typcategory = 'S' AND t.typname <> 'citext') AS is_text, \
             COALESCE(c.collisdeterministic, true) AS exact \
             FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid \
             LEFT JOIN pg_collation c ON c.oid = a.attcollation \
             WHERE a.attrelid = to_regclass($1) AND a.attname = $2 AND NOT a.attisdropped",
        )
        .bind(quote_table(table))
        .bind(column)
        .select()
        .await?;
    let Some(found) = found.first() else {
        return Err(refusal(format!(
            "the table `{table}` doesn't exist, or has no column `{column}`"
        )));
    };
    if !found.try_get::<bool>("exact")? {
        return Err(refusal(format!(
            "`{table}.{column}` has a nondeterministic collation, which counts different tenants' \
             keys as equal; give it the collation \"C\""
        )));
    }
    let key = if found.try_get::<bool>("is_text")? {
        format!("current_setting('{SETTING}', true)")
    } else {
        // A session that has had the setting and lost it reports an empty text.
        format!(
            "NULLIF(current_setting('{SETTING}', true), '')::{}",
            found.try_get::<String>("type")?
        )
    };
    add_policies(tx, table, &format!("{} = {key}", quote(column))).await
}

/// Keep `table`'s rows to those whose `foreign_key` is a `parent` row (by its `parent_key`) of the
/// current tenant, for a table without a tenant column. `parent` must be protected itself, with
/// [`protect`] or this. The foreign key needs an index, as for any join.
///
/// # Errors
///
/// [`TenancyError::RowLevelSecurity`] on another driver, or when `parent` isn't protected, and the
/// statements' errors.
pub async fn protect_child(
    tx: &mut Transaction<'_>,
    table: &str,
    foreign_key: &str,
    parent: &str,
    parent_key: &str,
) -> laravel::Result<()> {
    require_postgres(tx)?;
    let protected = tx
        .query(AssertSqlSafe(format!(
            "SELECT {} FROM pg_class c WHERE c.oid = to_regclass($1)",
            protected_sql()
        )))
        .bind(quote_table(parent))
        .scalar::<bool>()
        .await?;
    if protected != Some(true) {
        return Err(refusal(format!(
            "`{parent}`, which `{table}` belongs to, doesn't exist or isn't protected: protect it \
             first"
        )));
    }
    // The parent's own policies hold inside this one's subquery.
    let theirs = format!(
        "EXISTS (SELECT 1 FROM {parent} AS tenancy_parent WHERE tenancy_parent.{key} = {table}.{fk})",
        parent = quote_table(parent),
        key = quote(parent_key),
        table = quote_table(table),
        fk = quote(foreign_key),
    );
    add_policies(tx, table, &theirs).await
}

async fn add_policies(tx: &mut Transaction<'_>, table: &str, theirs: &str) -> laravel::Result<()> {
    let table = quote_table(table);
    let mut statements = vec![
        format!("ALTER TABLE {table} ENABLE ROW LEVEL SECURITY"),
        format!("ALTER TABLE {table} FORCE ROW LEVEL SECURITY"),
    ];
    for (name, kind) in POLICIES {
        statements.push(format!("DROP POLICY IF EXISTS {name} ON {table}"));
        statements.push(format!(
            "CREATE POLICY {name} ON {table} AS {kind} FOR ALL TO PUBLIC \
             USING ({theirs}) WITH CHECK ({theirs})"
        ));
    }
    for statement in statements {
        tx.query(AssertSqlSafe(statement)).statement().await?;
    }
    Ok(())
}

/// Undo [`protect`] or [`protect_child`]: drop the policies, and turn row-level security off for
/// `table`.
///
/// # Errors
///
/// [`TenancyError::RowLevelSecurity`] on another driver, and the statements' errors.
pub async fn unprotect(tx: &mut Transaction<'_>, table: &str) -> laravel::Result<()> {
    require_postgres(tx)?;
    let table = quote_table(table);
    let mut statements: Vec<String> = POLICIES
        .iter()
        .map(|(name, _)| format!("DROP POLICY IF EXISTS {name} ON {table}"))
        .collect();
    statements.push(format!("ALTER TABLE {table} NO FORCE ROW LEVEL SECURITY"));
    statements.push(format!("ALTER TABLE {table} DISABLE ROW LEVEL SECURITY"));
    for statement in statements {
        tx.query(AssertSqlSafe(statement)).statement().await?;
    }
    Ok(())
}

/// An SQL condition on `pg_class c`: row-level security is on for everyone, with both policies.
fn protected_sql() -> String {
    let policies = POLICIES
        .iter()
        .map(|(name, kind)| {
            format!(
                "EXISTS (SELECT 1 FROM pg_policy p WHERE p.polrelid = c.oid \
                 AND p.polname = '{name}' AND p.polcmd = '*' AND p.polpermissive = {})",
                *kind == "PERMISSIVE"
            )
        })
        .collect::<Vec<_>>()
        .join(" AND ");
    format!("(c.relrowsecurity AND c.relforcerowsecurity AND {policies})")
}

/// Whether row-level security is on, as configured.
pub(crate) fn enabled(config: &TenancyConfig) -> bool {
    config.mode == Mode::SingleDatabase && config.row_level_security
}

/// The connection tenants' connections are copies of.
pub(crate) fn source(config: &TenancyConfig) -> String {
    config
        .row_connection
        .clone()
        .unwrap_or_else(|| laravel::config().database.default.clone())
}

/// At boot: fail unless row-level security can work as configured. Nothing connects.
pub(crate) fn check_settings(
    config: &TenancyConfig,
    manager: &laravel::db::DatabaseManager,
    default: &str,
) -> laravel::Result<()> {
    if !config.row_level_security {
        return Ok(());
    }
    if config.mode != Mode::SingleDatabase {
        return Err(refusal(
            "it's for `Mode::SingleDatabase`; with a database per tenant there are no other \
             tenants' rows to hide",
        ));
    }
    for name in [default, config.row_connection.as_deref().unwrap_or(default)] {
        let driver = manager.connection(name)?.driver();
        if driver != Driver::Postgres {
            return Err(refusal(format!(
                "only PostgreSQL has it, and the connection `{name}` is on {driver}"
            )));
        }
    }
    Ok(())
}

/// The tables [`check`] asks about: those declared, and those configured.
fn declared(config: &TenancyConfig) -> Vec<String> {
    let mut tables: Vec<String> = crate::models::registered_tenant_tables()
        .chain(config.tenant_tables.iter().cloned())
        .collect();
    tables.sort();
    tables.dedup();
    tables
}

/// Each declared table that isn't protected, on `connection`: without policies, or not there for
/// its role to find. One that's made later could have none, and nothing would look again.
pub(crate) async fn unprotected(
    connection: &Connection,
    config: &TenancyConfig,
) -> laravel::Result<Vec<String>> {
    let mut found = Vec::new();
    for table in declared(config) {
        // A view reads its tables as its owner, whom forced policies hold for too, or as the tenant.
        let problem = connection
            .query(AssertSqlSafe(format!(
                "SELECT CASE WHEN c.relkind IN ('r', 'p') THEN \
                 CASE WHEN {} THEN '' ELSE 'without' END \
                 WHEN c.relkind <> 'v' THEN ' (policies can''t be put on it: it isn''t a table)' \
                 WHEN (r.rolsuper OR r.rolbypassrls) AND NOT COALESCE(c.reloptions && \
                 ARRAY['security_invoker=true', 'security_invoker=on', 'security_invoker=1'], false) \
                 THEN ' (a view whose owner policies don''t apply to: make it `security_invoker`)' \
                 ELSE '' END FROM pg_class c JOIN pg_roles r ON r.oid = c.relowner \
                 WHERE c.oid = to_regclass($1)",
                protected_sql()
            )))
            .bind(quote_table(&table))
            .scalar::<String>()
            .await?;
        match problem.as_deref() {
            Some("") => {}
            Some("without") => found.push(table),
            Some(why) => found.push(format!("{table}{why}")),
            None => found.push(format!(
                "{table} (there's no such table on the search path)"
            )),
        }
    }
    Ok(found)
}

/// Each table with a foreign key to a protected one and no policies itself: one whose rows belong
/// to tenants too, or a central table that refers to them.
pub(crate) async fn unprotected_children(connection: &Connection) -> laravel::Result<Vec<String>> {
    connection
        .query(AssertSqlSafe(format!(
            "SELECT DISTINCT c.oid::regclass::text AS name FROM pg_constraint f \
             JOIN pg_class c ON c.oid = f.conrelid JOIN pg_class parent ON parent.oid = f.confrelid \
             WHERE f.contype = 'f' AND NOT {} AND parent.relforcerowsecurity AND EXISTS \
             (SELECT 1 FROM pg_policy p WHERE p.polrelid = parent.oid AND p.polname = '{}') \
             ORDER BY 1",
            protected_sql(),
            POLICIES[1].0
        )))
        .select()
        .await?
        .iter()
        .map(|row| row.try_get::<String>("name"))
        .collect()
}

/// Before the first tenant is entered: the role must be one that policies hold for, and every
/// declared table must have them.
pub(crate) async fn check(connection: &Connection, config: &TenancyConfig) -> laravel::Result<()> {
    let bypasses = connection
        .query(
            "SELECT (rolsuper OR rolbypassrls) AS bypasses, rolname::text AS name \
             FROM pg_roles WHERE rolname = current_user",
        )
        .select()
        .await?;
    if let Some(role) = bypasses.first()
        && role.try_get::<bool>("bypasses")?
    {
        return Err(refusal(format!(
            "the connection `{}` logs in as `{}`, a superuser or a role with `BYPASSRLS`, which \
             policies don't apply to. Use an ordinary role, or name a connection that does in \
             `row_connection`",
            connection.name(),
            role.try_get::<String>("name")?
        )));
    }
    let missing = unprotected(connection, config).await?;
    if missing.is_empty() {
        return Ok(());
    }
    Err(refusal(format!(
        "these tenant tables have no policies: {}. Add them in a migration with `rls::protect` or \
         `rls::protect_child`, and run `migrate`",
        missing.join(", ")
    )))
}

/// Run `work`, central code about the tenant `key`'s rows, on the tenant's connection when
/// row-level security is on, and as it is otherwise.
pub(crate) async fn on_rows_of<T>(
    key: &TenantKey,
    work: impl Future<Output = laravel::Result<T>>,
) -> laravel::Result<T> {
    let config = with_config(Clone::clone)?;
    if !enabled(&config) {
        return work.await;
    }
    let connections: std::sync::Arc<TenantConnections> =
        laravel::resolve::<TenantConnections>().await?.into();
    let (name, _lease) = Box::pin(connections.enter_rows(key, &config)).await?;
    laravel::db::using_connection(name, work).await
}

/// Why a PostgreSQL statement in a tenant's scope is refused: it may change whose rows the
/// session sees.
pub(crate) fn changes_tenant(sql: &str) -> Option<&'static str> {
    let plain: String = sql
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '"')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if plain.contains(SETTING) {
        return Some("the statement names the setting that says whose rows a session sees");
    }
    let resets = plain.split(';').any(|statement| {
        [
            "resetall",
            "discardall",
            "setrole",
            "setlocalrole",
            "setsessionrole",
            "resetrole",
            "setsessionauthorization",
            "setlocalsessionauthorization",
            "resetsessionauthorization",
        ]
        .iter()
        .any(|start| statement.starts_with(start))
    });
    resets.then_some("the statement changes the session's role or resets its settings")
}

#[cfg(test)]
mod tests {
    use super::{changes_tenant, quote_table};

    #[test]
    fn statements_that_change_whose_rows_are_seen_are_refused() {
        for refused in [
            "SET tenancy.tenant_key = 'globex'",
            "set local \"tenancy\" . \"tenant_key\" to 'globex'",
            "SELECT set_config('tenancy.tenant_key', 'globex', false)",
            "RESET ALL",
            "SELECT 1; discard all",
            "SET ROLE postgres",
            "RESET  SESSION AUTHORIZATION",
        ] {
            assert!(changes_tenant(refused).is_some(), "{refused}");
        }
        for allowed in [
            "SELECT tenant_key FROM settings",
            "SET LOCAL statement_timeout = '1s'",
            "UPDATE users SET role = 'admin'",
        ] {
            assert!(changes_tenant(allowed).is_none(), "{allowed}");
        }
    }

    #[test]
    fn names_are_quoted() {
        assert_eq!(quote_table("app.po\"sts"), "\"app\".\"po\"\"sts\"");
    }
}
