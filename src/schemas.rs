//! A PostgreSQL schema per tenant, in the central database: what
//! [`Isolation::Schema`](crate::Isolation::Schema) asks for.
//!
//! A schema stands in for a database everywhere else in the package: it has the name the tenant's
//! database would have, the same marker, identity, migrations table, migration lock and drop lock,
//! and is made, migrated and dropped by the same code. What differs is here and in
//! [`PostgresDatabaseManager`](crate::database::PostgresDatabaseManager), which makes and drops
//! schemas inside such a tenant's placement scope.
//!
//! The tenant's connection reaches the central database, and every one of its sessions starts by
//! setting `search_path` to the tenant's schema, then the
//! [extension schemas](crate::TenancyConfig::postgres_extension_schemas), and `pg_temp` last.
//! `public` isn't on it: a table the tenant lacks is an error, never the central table of that
//! name. The statement that sets it starts with [`MARK`], so a connection itself says which schema
//! it's for, whatever scope it's used in.
//!
//! A schema is a weaker wall than a database: without a role per tenant
//! ([`tenant_database_users`](crate::TenancyConfig::tenant_database_users)) the connection may read
//! every schema in the database, and only [`leaves`] stops a statement that names one.

use laravel::config::database::ConnectionConfig;
use laravel::db::{AssertSqlSafe, Connection, Driver, SqlSafeStr as _};

use crate::config::with_config;
use crate::sql::{Dialect, Token};
use crate::{TenancyConfig, TenancyError, TenantKey};

/// How the statement that sets a tenant session's search path starts.
const MARK: &str = "/* tenancy schema */ SET search_path TO \"";

/// The error for tenant `key`, which asks for a schema it can't have.
fn refusal(key: &TenantKey, reason: impl Into<String>) -> laravel::Error {
    TenancyError::TenantSchema {
        key: key.to_string(),
        reason: reason.into(),
    }
    .into_error()
}

/// Fail unless tenant `key` may have the schema `name`.
pub(crate) fn check(
    config: &TenancyConfig,
    key: &TenantKey,
    name: &str,
    tracked: bool,
    server: bool,
) -> laravel::Result<()> {
    if crate::driver::tenant_driver(config)? != Driver::Postgres {
        return Err(refusal(key, "only PostgreSQL has schemas of this kind"));
    }
    if server {
        return Err(refusal(
            key,
            "schemas are in the central database, so the tenant can't be on a registered server too",
        ));
    }
    if !tracked {
        return Err(refusal(
            key,
            "only a tenant that stores its database's identity (`Tenant::database_identity`) may \
             have a schema, since the identity is what shows the schema is its own",
        ));
    }
    if name == "public" || name == "information_schema" || name.starts_with("pg_") {
        return Err(refusal(
            key,
            format!("`{name}` is a schema PostgreSQL has already"),
        ));
    }
    let _ = central(config, key)?;
    Ok(())
}

/// The central database's name.
pub(crate) fn central(config: &TenancyConfig, key: &TenantKey) -> laravel::Result<String> {
    crate::connections::central_database(config).ok_or_else(|| {
        refusal(
            key,
            "the central connection doesn't say which database it's in",
        )
    })
}

/// The database that `name`, the current tenant's, is a schema of; `None` when it's a database.
pub(crate) fn home(name: &str) -> laravel::Result<Option<String>> {
    with_config(|config| crate::placement::schema_home(config, name))?
}

/// At boot: fail when an extension schema could be a tenant's, or is the central tables'.
pub(crate) fn check_settings(config: &TenancyConfig) -> laravel::Result<()> {
    for schema in &config.postgres_extension_schemas {
        let plain = !schema.is_empty()
            && schema.len() <= 63
            && schema
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        if !plain || schema == "public" || schema.starts_with(&config.database_prefix) {
            return Err(laravel::Error::msg(format!(
                "`postgres_extension_schemas` can't have `{schema}`: every tenant with a schema \
                 reads from these, so each must be a schema of its own for extensions, not \
                 `public` and not under `database_prefix`, named with letters, digits and `_`"
            )));
        }
    }
    Ok(())
}

/// Make `connection` start every session in `schema`. Both are checked names, with nothing in
/// them to escape.
pub(crate) fn enter(connection: &mut ConnectionConfig, schema: &str, config: &TenancyConfig) {
    use std::fmt::Write as _;
    let mut sql = format!("{MARK}{schema}\"");
    for extensions in &config.postgres_extension_schemas {
        let _ = write!(sql, ", \"{extensions}\"");
    }
    sql.push_str(", pg_temp");
    connection.init_sql.push(AssertSqlSafe(sql).into_sql_str());
}

/// The schema `connection`'s sessions start in, when [`enter`] put them in one.
pub(crate) fn of(connection: &ConnectionConfig) -> Option<String> {
    connection.init_sql.iter().rev().find_map(|sql| {
        let rest = sql.as_str().strip_prefix(MARK)?;
        rest.split_once('"').map(|(schema, _)| schema.to_owned())
    })
}

/// `sql`, one of the package's own statements about its tables in `public`, for the schema
/// `connection` is in.
pub(crate) fn sql(connection: &Connection, sql: &str) -> AssertSqlSafe<String> {
    AssertSqlSafe(match of(connection.configuration()) {
        Some(schema) => in_schema(sql, &schema),
        None => sql.to_owned(),
    })
}

/// `sql` with the package's tables, and `public` as a name, in `schema`.
pub(crate) fn in_schema(sql: &str, schema: &str) -> String {
    sql.replace("public.tenant_", &format!("\"{schema}\".tenant_"))
        .replace("'public'", &format!("'{schema}'"))
}

/// Why a statement on the connection of the tenant in `schema` is refused: it names another
/// schema the package knows of, or changes where names are looked up.
///
/// As the rest of the backstop, it reads the statement, not what a function or a `DO` block runs.
pub(crate) fn leaves(sql: &str, schema: &str, prefix: &str) -> Option<&'static str> {
    let tokens = crate::sql::tokens(sql, Dialect::Postgres);
    let word = |token: Option<&Token>| match token {
        Some(Token::Word(word) | Token::Quoted(word)) => Some(word.clone()),
        _ => None,
    };
    for statement in tokens.split(|token| *token == Token::Punct(';')) {
        let first = word(statement.first());
        let second = word(statement.get(1));
        let setting = match second.as_deref() {
            Some("local" | "session") => word(statement.get(2)),
            _ => second,
        };
        if matches!(
            (first.as_deref(), setting.as_deref()),
            (Some("set"), Some("search_path" | "schema"))
                | (Some("reset"), Some("search_path" | "all"))
                | (Some("discard"), Some("all"))
        ) {
            return Some(
                "the statement changes the search path, which keeps it in the tenant's schema",
            );
        }
    }
    for window in tokens.windows(3) {
        match window {
            [Token::Word(call), Token::Punct('('), Token::Str(setting)]
                if call == "set_config" && setting.eq_ignore_ascii_case("search_path") =>
            {
                return Some(
                    "the statement changes the search path, which keeps it in the tenant's schema",
                );
            }
            [
                Token::Word(first) | Token::Quoted(first),
                Token::Punct('.'),
                Token::Word(_) | Token::Quoted(_),
            ] if first == "public" => {
                return Some("it names another schema than the tenant's");
            }
            [Token::Word(create), Token::Word(extension), _]
                if create == "create" && extension == "extension" =>
            {
                return Some(
                    "an extension is the whole database's: made in one tenant's schema, the others \
                     don't find it, and it goes with that tenant. Install it in a schema listed in \
                     `postgres_extension_schemas`",
                );
            }
            _ => {}
        }
    }
    if names_prefixed_schema(&tokens, schema, prefix) {
        return Some("it names another schema than the tenant's");
    }
    None
}

/// Whether the statement names a schema under `prefix` other than `schema`. In `a.b`, `a` is a
/// schema or a table whose column `b` is, and a tenant's tables may start with the prefix too: it's
/// taken for a table only where the statement also names it where a table's name stands (an alias
/// isn't enough), and it doesn't stand there itself.
fn names_prefixed_schema(tokens: &[Token], schema: &str, prefix: &str) -> bool {
    let name = |at: usize| match tokens.get(at) {
        Some(Token::Word(name) | Token::Quoted(name)) => Some(name.as_str()),
        _ => None,
    };
    let dot = |at: usize| tokens.get(at) == Some(&Token::Punct('.'));
    // Whether what stands at `at` is a table's name. `FROM` is also part of `IS DISTINCT FROM a.b`
    // and `extract(epoch FROM a.b)`.
    let for_a_table = |at: usize| match at.checked_sub(1).and_then(name) {
        Some("from") => {
            let earlier = at.checked_sub(2).and_then(name);
            let in_call = at.checked_sub(3).and_then(|open| tokens.get(open))
                == Some(&Token::Punct('('))
                && earlier.is_some_and(|word| !matches!(word, "select" | "delete"));
            earlier != Some("distinct") && !in_call
        }
        before => matches!(
            before,
            Some(
                "join" | "into" | "update" | "table" | "only" | "truncate" | "references" | "using"
            )
        ),
    };
    (0..tokens.len()).any(|at| {
        let Some(first) = name(at).filter(|first| first.starts_with(prefix) && *first != schema)
        else {
            return false;
        };
        let before = at.checked_sub(1);
        // `first` starts the name: not the `b` of `a.b`.
        if before.is_some_and(dot) || !dot(at + 1) || name(at + 2).is_none() {
            return false;
        }
        let named_alone = (0..tokens.len())
            .any(|other| name(other) == Some(first) && !dot(other + 1) && for_a_table(other));
        for_a_table(at) || dot(at + 3) || !named_alone
    })
}

#[cfg(test)]
mod tests {
    use super::{in_schema, leaves};

    #[test]
    fn statements_that_leave_the_schema_are_refused() {
        for refused in [
            "SELECT * FROM public.users",
            "SELECT * FROM \"tenant_globex\".posts",
            "INSERT INTO tenant_globex . posts VALUES (1)",
            "SET search_path TO public",
            "set local \"search_path\" = public; SELECT 1",
            "SET SESSION SCHEMA 'public'",
            "SELECT set_config('search_path', 'public', false)",
            "SELECT 1; RESET ALL",
            "DISCARD ALL",
            "SELECT * FROM notes, tenant_globex.posts",
            "SELECT tenant_globex.posts.id FROM tenant_globex",
            "DELETE FROM tenant_globex.posts USING tenant_globex",
            "SELECT * FROM notes, tenant_globex.posts tenant_globex",
            "SELECT * FROM notes, tenant_globex.posts AS tenant_globex",
            "DELETE FROM notes USING tenant_globex.posts AS tenant_globex",
            "CREATE EXTENSION IF NOT EXISTS citext",
        ] {
            assert!(
                leaves(refused, "tenant_acme", "tenant_").is_some(),
                "{refused}"
            );
        }
        for allowed in [
            "SELECT posts.id FROM posts",
            "SELECT * FROM \"tenant_acme\".posts",
            "SELECT 'public.users'",
            "SELECT \"tenant_settings\".\"id\" FROM \"tenant_settings\" JOIN \"notes\" ON \"notes\".\"id\" = \"tenant_settings\".\"note_id\"",
            "SELECT * FROM notes JOIN tenant_settings ON notes.a IS DISTINCT FROM tenant_settings.a",
            "SELECT extract(epoch FROM tenant_settings.at) FROM tenant_settings",
            "UPDATE tenant_settings SET a = 1 WHERE tenant_settings.id = 2",
            "SET LOCAL statement_timeout = '1s'",
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql SET search_path = tenant_acme, pg_temp AS 'SELECT 1'",
        ] {
            assert!(
                leaves(allowed, "tenant_acme", "tenant_").is_none(),
                "{allowed}"
            );
        }
    }

    #[test]
    fn the_packages_statements_move_to_the_schema() {
        assert_eq!(
            in_schema(
                "SELECT to_regclass('public.tenant_provisioning')",
                "tenant_a-b"
            ),
            "SELECT to_regclass('\"tenant_a-b\".tenant_provisioning')"
        );
    }
}
