//! A backstop on tenant connections: statements that reach outside the tenant's own database, or
//! manage the database server, are refused.
//!
//! **This is a backstop, not a boundary.** On PostgreSQL a connection can't read or write another
//! database's rows, but it logs in as the template's role, and server-wide statements (on
//! databases, roles, tablespaces and the server's settings) aren't bound to the database the
//! connection is in: what that role may do, a tenant connection may do. On MySQL a tenant connection logs in as the template's
//! user, which can reach every database it was granted (every tenant's, with the grant the docs
//! describe), and on SQLite any connection can `ATTACH` any file it can open. This module reads
//! each statement on a tenant connection and refuses the forms that name another database. It
//! can't prove a statement stays inside the tenant's database: a form it doesn't know, a stored
//! routine, or a view defined elsewhere is not seen. Per-tenant database users
//! (`tenant_database_users`, on MySQL) are the boundary.
//!
//! On MySQL a tenant connection's statement is refused when, in either reading of the dialect:
//!
//! - the lexer can't classify it ([`has_unreadable`]);
//! - it starts with `USE`, or creates, drops, alters or renames a database or schema;
//! - a name with three or more parts (`db.table.column`), a two-part name in a table position
//!   (`FROM db.table`, `JOIN`, `INTO`, `UPDATE`, `TABLE`, `HANDLER`, …), or a two-part name
//!   called as a function (`db.routine(…)`) has a first part other than the tenant's database
//!   or `information_schema` (which the package's own queries read);
//! - any two-part name's first part is another database the package knows of: another name with
//!   the tenant prefix, the central or template database, or `mysql`, `sys` or
//!   `performance_schema`.
//!
//! On SQLite a tenant connection's statement is refused when the lexer can't classify it, or it
//! holds `ATTACH`, `DETACH` or `VACUUM … INTO`.
//!
//! In single-database mode, inside a tenant's scope, [`check_in_tenant_scope`] refuses the
//! statement-level forms: `USE` and database statements on MySQL, `ATTACH`, `DETACH` and
//! `VACUUM … INTO` on SQLite, and the server-wide statements below on PostgreSQL. What the lexer
//! can't read is left to the single-database write guard, which refuses it there.
//!
//! On PostgreSQL a tenant connection's statement is refused when the lexer can't classify it, or
//! any statement in it ([`postgres_server_reason`]):
//!
//! - creates, alters or drops a database, role, user, group or tablespace (`CREATE USER MAPPING`
//!   and its kin included);
//! - is `ALTER SYSTEM`, `REASSIGN OWNED` or `DROP OWNED`;
//! - grants or revokes role membership (a `GRANT` or `REVOKE` with no `ON`), or grants or
//!   revokes privileges `ON DATABASE` or `ON TABLESPACE`.
//!
//! The same statements are refused in single-database mode inside a tenant's scope. What this
//! can't see on PostgreSQL: SQL built at run time (a `DO` block, a function that runs `EXECUTE`,
//! `dblink`), and functions that act on the server, such as `pg_terminate_backend`. `DO` blocks
//! aren't refused there, since tenant migrations use them. The role the connections use is the
//! boundary: see the PostgreSQL database page.

use laravel::db::Driver;

use crate::TenancyError;
use crate::sql::{Dialect, Token, has_unreadable, lexings};

/// The databases a MySQL tenant connection must not name, besides its own.
#[derive(Debug, Clone, Default)]
pub(crate) struct Others {
    /// The tenant prefix, so every other tenant's database is recognised.
    pub(crate) prefix: String,
    /// The central and template databases.
    pub(crate) protected: Vec<String>,
    /// Whether the backstop runs: [`TenancyConfig::sql_backstop`](crate::TenancyConfig::sql_backstop).
    pub(crate) enabled: bool,
}

const DYNAMIC: &str = "`DO`, `PREPARE`, `EXECUTE` and `DEALLOCATE` run SQL the package can't read";

const UNREADABLE: &str = "the statement has something the package can't read";

/// Why a server-wide PostgreSQL statement is refused.
const SERVER: &str = "tenant connections don't manage the server (databases, roles, tablespaces, server settings or ownership)";

/// MySQL's system schemas a tenant connection never needs.
const SYSTEM_SCHEMAS: &[&str] = &["mysql", "sys", "performance_schema"];

/// Words after which a table (possibly `db.table`) follows on MySQL.
const TABLE_POSITIONS: &[&str] = &[
    "from", "join", "into", "update", "table", "truncate", "using", "insert", "replace", "delete",
    "handler", "describe", "desc", "explain",
];

/// Words that end a table list.
const LIST_ENDS: &[&str] = &[
    "select",
    "where",
    "on",
    "set",
    "values",
    "value",
    "group",
    "order",
    "limit",
    "having",
    "union",
    "returning",
    "partition",
    "window",
    "for",
    "into",
];

/// Refuse `sql` on the tenant connection to `database`, as described in the module docs.
pub(crate) fn check(
    connection: &str,
    driver: Driver,
    sql: &str,
    database: &str,
    others: &Others,
) -> laravel::Result<()> {
    let refused = if crate::sql::has_nul(sql) {
        // On every driver, PostgreSQL's included: see `sql::has_nul`.
        Some("the statement has a NUL byte")
    } else {
        match driver {
            Driver::MySql | Driver::MariaDb => mysql_reason(sql, database, others),
            Driver::Sqlite => sqlite_reason(sql),
            Driver::Postgres => postgres_reason(sql),
        }
    };
    match refused {
        Some(reason) => Err(TenancyError::OutsideTenantDatabase {
            connection: connection.to_owned(),
            reason,
        }
        .into_error()),
        None => Ok(()),
    }
}

/// In single-database mode, inside a tenant's scope: refuse what [`check`] refuses on a tenant
/// connection for managing the server or reaching other databases: on PostgreSQL the
/// server-wide statements, on MySQL `USE` and database statements, on SQLite `ATTACH`,
/// `DETACH` and `VACUUM INTO`. Central code isn't checked.
pub(crate) fn check_in_tenant_scope(
    connection: &str,
    driver: Driver,
    sql: &str,
) -> laravel::Result<()> {
    if matches!(crate::tenancy::checked_key(), Ok(None)) {
        return Ok(());
    }
    // A statement the lexer can't read, and dynamic SQL, are the write guard's to refuse, which
    // it does for every statement in a tenant scope (`UncheckedTenantWrite`), so their error
    // stays the same.
    let dialect = Dialect::of(driver);
    if has_unreadable(sql, dialect) {
        return Ok(());
    }
    let reason = match driver {
        Driver::Postgres => {
            postgres_server_reason(&crate::sql::tokens(sql, dialect)).or_else(|| {
                crate::config::with_config(crate::rls::enabled)
                    .unwrap_or(false)
                    .then(|| crate::rls::changes_tenant(sql))
                    .flatten()
            })
        }
        Driver::MySql | Driver::MariaDb => lexings(sql, dialect)
            .iter()
            .find_map(|tokens| mysql_statement_reason(tokens)),
        Driver::Sqlite => sqlite_file_reason(sql),
    };
    match reason {
        Some(reason) => Err(TenancyError::OutsideTenantDatabase {
            connection: connection.to_owned(),
            reason,
        }
        .into_error()),
        None => Ok(()),
    }
}

fn postgres_reason(sql: &str) -> Option<&'static str> {
    if has_unreadable(sql, Dialect::Postgres) {
        // A control character or a `U&` name could split or join the words the server reads.
        return Some(UNREADABLE);
    }
    postgres_server_reason(&crate::sql::tokens(sql, Dialect::Postgres))
}

/// The server-wide statements a PostgreSQL tenant connection may not run, in any statement of
/// `tokens`. A dollar-quoted body is one literal token, so a `DO` block's or a function's body is
/// never read: see the module docs.
fn postgres_server_reason(tokens: &[Token]) -> Option<&'static str> {
    for statement in tokens.split(|token| *token == Token::Punct(';')) {
        let at = |index: usize| statement.get(index).and_then(word);
        let refused = matches!(
            (at(0), at(1)),
            (
                Some("create" | "alter" | "drop"),
                Some("database" | "role" | "user" | "group" | "tablespace")
            ) | (Some("alter"), Some("system"))
                | (Some("reassign" | "drop"), Some("owned"))
        );
        if refused {
            return Some(SERVER);
        }
        // `GRANT` is reserved, so it's never a bare identifier: it may start a statement, or
        // follow `CREATE SCHEMA …` or `ALTER DEFAULT PRIVILEGES …`. `REVOKE` isn't reserved, so it
        // counts only where a statement can hold one.
        let default_privileges = at(0) == Some("alter") && at(1) == Some("default");
        for (index, token) in statement.iter().enumerate() {
            let verb = match word(token) {
                Some("grant") => "to",
                Some("revoke") if index == 0 || default_privileges => "from",
                _ => continue,
            };
            if grant_reaches_server(&statement[index + 1..], verb) {
                return Some(SERVER);
            }
        }
    }
    None
}

/// Whether the `GRANT` or `REVOKE` clause in `rest` (after the verb) grants role membership (no
/// `ON` before `TO` or `FROM`) or acts `ON DATABASE` or `ON TABLESPACE`.
fn grant_reaches_server(rest: &[Token], target: &str) -> bool {
    let mut depth = 0_usize;
    for (index, token) in rest.iter().enumerate() {
        match token {
            Token::Punct('(') => depth += 1,
            Token::Punct(')') => depth = depth.saturating_sub(1),
            Token::Word(word) if depth == 0 && word == "on" => {
                return matches!(
                    rest.get(index + 1).and_then(self::word),
                    Some("database" | "tablespace")
                );
            }
            Token::Word(word) if depth == 0 && word == target => return true,
            _ => {}
        }
    }
    false
}

fn sqlite_reason(sql: &str) -> Option<&'static str> {
    if has_unreadable(sql, Dialect::Sqlite) {
        return Some(UNREADABLE);
    }
    if crate::sql::runs_dynamic_sql(sql, Dialect::Sqlite) {
        return Some(DYNAMIC);
    }
    sqlite_file_reason(sql)
}

/// `ATTACH`, `DETACH` and `VACUUM … INTO`: statements that reach other database files.
fn sqlite_file_reason(sql: &str) -> Option<&'static str> {
    for tokens in lexings(sql, Dialect::Sqlite) {
        let words = || tokens.iter().filter_map(word);
        if words().any(|word| word == "attach" || word == "detach") {
            return Some("`ATTACH` and `DETACH` reach other database files");
        }
        let mut statement_is_vacuum = false;
        for token in &tokens {
            match token {
                Token::Punct(';') => statement_is_vacuum = false,
                Token::Word(word) if word == "vacuum" => statement_is_vacuum = true,
                Token::Word(word) if word == "into" && statement_is_vacuum => {
                    return Some("`VACUUM INTO` writes another database file");
                }
                _ => {}
            }
        }
    }
    None
}

fn word(token: &Token) -> Option<&str> {
    match token {
        Token::Word(word) => Some(word),
        _ => None,
    }
}

fn name(token: &Token) -> Option<&str> {
    match token {
        Token::Word(name) | Token::Quoted(name) => Some(name),
        _ => None,
    }
}

fn mysql_reason(sql: &str, database: &str, others: &Others) -> Option<&'static str> {
    if has_unreadable(sql, Dialect::MySql) {
        return Some(UNREADABLE);
    }
    if crate::sql::runs_dynamic_sql(sql, Dialect::MySql) {
        return Some(DYNAMIC);
    }
    lexings(sql, Dialect::MySql)
        .iter()
        .find_map(|tokens| mysql_tokens_reason(tokens, database, others))
}

fn mysql_tokens_reason(tokens: &[Token], database: &str, others: &Others) -> Option<&'static str> {
    if let Some(reason) = mysql_statement_reason(tokens) {
        return Some(reason);
    }
    mysql_names_reason(tokens, database, others)
}

/// Statement-level verbs: `USE`, and creating, dropping, altering or renaming a database.
fn mysql_statement_reason(tokens: &[Token]) -> Option<&'static str> {
    let mut first = true;
    for (index, token) in tokens.iter().enumerate() {
        if *token == Token::Punct(';') {
            first = true;
            continue;
        }
        if first && word(token) == Some("use") {
            return Some("`USE` switches to another database");
        }
        first = false;
        if matches!(word(token), Some("create" | "drop" | "alter" | "rename"))
            && matches!(
                tokens.get(index + 1).and_then(word),
                Some("database" | "schema" | "databases" | "schemas")
            )
        {
            return Some("tenant connections don't manage databases");
        }
    }
    None
}

/// Names of other databases, in table positions, dotted names and `SHOW … FROM`.
fn mysql_names_reason(tokens: &[Token], database: &str, others: &Others) -> Option<&'static str> {
    let own = |part: &str| {
        part.eq_ignore_ascii_case(database) || part.eq_ignore_ascii_case("information_schema")
    };
    if let Some(reason) = show_reason(tokens, &own) {
        return Some(reason);
    }
    let known_other = |part: &str| {
        let lower = part.to_ascii_lowercase();
        (!others.prefix.is_empty() && lower.starts_with(&others.prefix.to_ascii_lowercase()))
            || others
                .protected
                .iter()
                .any(|protected| protected.eq_ignore_ascii_case(part))
            || SYSTEM_SCHEMAS.contains(&lower.as_str())
    };

    // Whether a table list is open, per parenthesis depth.
    let mut in_tables = vec![false];
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        match token {
            Token::Punct('(') => {
                let inherited = *in_tables.last().unwrap_or(&false);
                in_tables.push(inherited);
            }
            Token::Punct(')') => {
                if in_tables.len() > 1 {
                    in_tables.pop();
                }
            }
            Token::Punct(';') => in_tables = vec![false],
            // `ON DUPLICATE KEY UPDATE` is followed by assignments, not tables, and an upsert reads
            // the new row there through an alias (`excluded`.`title`).
            Token::Word(word) if word == "update" && follows_duplicate_key(tokens, index) => {
                if let Some(open) = in_tables.last_mut() {
                    *open = false;
                }
            }
            Token::Word(word) if TABLE_POSITIONS.contains(&word.as_str()) => {
                if let Some(open) = in_tables.last_mut() {
                    *open = true;
                }
            }
            Token::Word(word) if LIST_ENDS.contains(&word.as_str()) => {
                if let Some(open) = in_tables.last_mut() {
                    *open = false;
                }
            }
            _ => {}
        }
        // A dotted name starting here.
        let starts_name = name(token).is_some()
            && index
                .checked_sub(1)
                .and_then(|before| tokens.get(before))
                .is_none_or(|before| *before != Token::Punct('.'));
        if starts_name {
            let mut parts = vec![name(token).unwrap_or_default()];
            let mut next = index + 1;
            while tokens.get(next) == Some(&Token::Punct('.')) {
                match tokens.get(next + 1) {
                    Some(part) if name(part).is_some() => {
                        parts.push(name(part).unwrap_or_default());
                        next += 2;
                    }
                    Some(Token::Punct('*')) => {
                        parts.push("*");
                        next += 2;
                    }
                    _ => break,
                }
            }
            if parts.len() >= 2 {
                let qualifier = parts[0];
                let names_a_database = parts.len() >= 3
                    || *in_tables.last().unwrap_or(&false)
                    || tokens.get(next) == Some(&Token::Punct('('));
                if (names_a_database && !own(qualifier))
                    || (!own(qualifier) && known_other(qualifier))
                {
                    return Some("the statement names another database");
                }
            }
            index = next;
            continue;
        }
        index += 1;
    }
    None
}

/// Whether the word at `index` comes right after `ON DUPLICATE KEY`.
fn follows_duplicate_key(tokens: &[Token], index: usize) -> bool {
    index
        .checked_sub(3)
        .and_then(|start| tokens.get(start..index))
        .is_some_and(|before| {
            before
                .iter()
                .map(word)
                .eq([Some("on"), Some("duplicate"), Some("key")])
        })
}

/// MySQL's `SHOW` statements name a database with a one-part name after `FROM` or `IN`
/// (`SHOW TABLES FROM db`, `SHOW COLUMNS FROM notes FROM db`), which the table-position rule
/// takes for a table (V-5). In a `SHOW` statement, a one-part name after `FROM` or `IN` must be
/// the tenant's own database, except the first one after `COLUMNS`, `FIELDS`, `INDEX`,
/// `INDEXES` or `KEYS`, which is the table.
fn show_reason(tokens: &[Token], own: &dyn Fn(&str) -> bool) -> Option<&'static str> {
    for statement in tokens.split(|token| *token == Token::Punct(';')) {
        if statement.first().and_then(word) != Some("show") {
            continue;
        }
        let mut table_first = false;
        let mut seen = 0;
        for (index, token) in statement.iter().enumerate() {
            match word(token) {
                Some("columns" | "fields" | "index" | "indexes" | "keys") if seen == 0 => {
                    table_first = true;
                }
                Some("from" | "in") => {
                    seen += 1;
                    let Some(target) = statement.get(index + 1).and_then(name) else {
                        continue;
                    };
                    let dotted = statement.get(index + 2) == Some(&Token::Punct('.'));
                    let is_table = table_first && seen == 1;
                    if !dotted && !is_table && !own(target) {
                        return Some("`SHOW … FROM` names another database");
                    }
                }
                _ => {}
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn others() -> Others {
        Others {
            prefix: "tenant_".into(),
            protected: vec!["central".into()],
            enabled: true,
        }
    }

    fn mysql(sql: &str) -> Option<&'static str> {
        mysql_reason(sql, "tenant_a", &others())
    }

    #[test]
    fn mysql_refuses_other_databases_and_allows_its_own() {
        for refused in [
            "SELECT body FROM `tenant_b`.notes",
            "SELECT body FROM tenant_b.notes",
            "INSERT INTO `tenant_b`.notes VALUES (1)",
            "INSERT INTO notes VALUES (1) ON DUPLICATE KEY UPDATE body = (SELECT body FROM crm.notes)",
            "INSERT INTO notes VALUES (1) ON DUPLICATE KEY UPDATE body = tenant_b.notes.body",
            "UPDATE tenant_b.notes SET body = 'x'",
            "DELETE FROM tenant_b.notes",
            "SELECT * FROM notes JOIN tenant_b.notes AS n ON 1",
            "SELECT * FROM notes, central.users",
            "SELECT * FROM (central.users)",
            "SELECT * FROM (SELECT 1) AS x, crm.customers",
            "SELECT crm.customers.name FROM notes",
            "SELECT crm.f(1)",
            "SELECT tenant_b.x FROM notes",
            "SELECT * FROM mysql.user",
            "USE tenant_b",
            "SELECT 1; use tenant_b",
            "DROP DATABASE tenant_b",
            "CREATE SCHEMA other",
            "SELECT * FROM {OJ tenant_b.notes}",
            "SELECT * FROM TENANT_B.notes",
            "TABLE tenant_b.notes",
            "HANDLER tenant_b.notes OPEN",
            "SELECT * FROM `te\u{f1}ant`.notes",
            "SELECT * FROM\x0btenant_b.notes",
            "SHOW TABLES FROM tenant_b",
            "SHOW FULL TABLES IN `tenant_b`",
            "SHOW COLUMNS FROM notes FROM tenant_b",
            "SHOW INDEX FROM notes IN crm",
            "SHOW TABLE STATUS FROM tenant_b",
            "SHOW TRIGGERS FROM central",
            "SHOW EVENTS IN tenant_b",
            "SHOW OPEN TABLES FROM tenant_b",
            "SELECT 1; SHOW TABLES FROM tenant_b",
            "PREPARE s FROM 'SELECT 1'",
            "EXECUTE s",
            "DEALLOCATE PREPARE s",
            "DO SLEEP(1)",
        ] {
            assert!(mysql(refused).is_some(), "{refused:?} was allowed");
        }
        for allowed in [
            "SELECT `notes`.`body` FROM `notes` WHERE `notes`.`id` = ?",
            "SELECT n.body FROM notes AS n",
            "SELECT * FROM tenant_a.notes",
            "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE()",
            "UPDATE notes SET body = 'tenant_b.notes' WHERE id = 1",
            "INSERT INTO notes (id, body) VALUES (1, 'x')",
            "insert into `notes` (`id`, `body`) values (?, ?) as `excluded` on duplicate key \
             update `body` = `excluded`.`body`",
            "SELECT GET_LOCK('x', 0)",
            "SELECT body FROM notes -- tenant_b.notes\n",
            "SHOW TABLES",
            "SHOW TABLES FROM tenant_a",
            "SHOW COLUMNS FROM notes",
            "SHOW FULL COLUMNS FROM `notes` FROM tenant_a",
            "SHOW INDEX FROM notes WHERE Key_name IN ('PRIMARY')",
            "SHOW TABLES LIKE 'no%'",
        ] {
            assert!(mysql(allowed).is_none(), "{allowed:?} was refused");
        }
    }

    #[test]
    fn postgres_refuses_server_statements_and_allows_tenant_ones() {
        for refused in [
            "CREATE DATABASE tenant_b",
            "ALTER DATABASE central SET work_mem = '64kB'",
            "DROP DATABASE tenant_b WITH (FORCE)",
            "drop database if exists \"tenant_b\"",
            "dRoP/* hidden */DaTaBaSe \"tenant_b\" -- trailing\n WiTh (FoRcE)",
            "SELECT 1; DROP DATABASE tenant_b",
            "SELECT 1;\nalter database tenant_b rename to x",
            "CREATE ROLE intruder",
            "CREATE USER intruder",
            "CREATE GROUP intruders",
            "ALTER ROLE CURRENT_USER SET statement_timeout = '1s'",
            "ALTER ROLE \"tenancy\" IN DATABASE tenant_b SET search_path = 'x'",
            "ALTER USER app PASSWORD 'x'",
            "ALTER GROUP admins ADD USER app",
            "DROP ROLE app",
            "DROP USER IF EXISTS app",
            "CREATE USER MAPPING FOR CURRENT_USER SERVER s",
            "GRANT pg_read_all_data TO app",
            "GRANT admins TO app WITH ADMIN OPTION",
            "grant \"admins\" to current_user",
            "REVOKE admins FROM app",
            "REVOKE ADMIN OPTION FOR admins FROM app",
            "ALTER SYSTEM SET work_mem = '64kB'",
            "ALTER SYSTEM RESET ALL",
            "CREATE TABLESPACE t LOCATION '/tmp'",
            "ALTER TABLESPACE t OWNER TO app",
            "DROP TABLESPACE t",
            "REASSIGN OWNED BY CURRENT_USER TO postgres",
            "DROP OWNED BY CURRENT_USER",
            "GRANT ALL ON DATABASE tenant_b TO PUBLIC",
            "GRANT CONNECT ON DATABASE \"tenant_b\" TO app",
            "REVOKE CONNECT ON DATABASE tenant_b FROM PUBLIC",
            "GRANT CREATE ON TABLESPACE t TO app",
            "CREATE SCHEMA s GRANT ALL ON DATABASE tenant_b TO PUBLIC",
            "SELECT 1\x0b; DROP DATABASE x",
            "DROP\x0bDATABASE x",
            "SELECT U&\"d\\0061ta\" FROM notes",
        ] {
            assert!(
                postgres_reason(refused).is_some(),
                "{refused:?} was allowed"
            );
        }
        for allowed in [
            "SELECT * FROM notes WHERE id = $1",
            "INSERT INTO notes (body) VALUES ('DROP DATABASE central')",
            "CREATE TABLE notes (id bigserial PRIMARY KEY, role text, owned boolean)",
            "ALTER TABLE users ADD COLUMN role text",
            "ALTER TABLE users DROP COLUMN role",
            "CREATE EXTENSION IF NOT EXISTS pgcrypto",
            "CREATE EXTENSION IF NOT EXISTS \"uuid-ossp\" WITH SCHEMA public",
            "CREATE SCHEMA reports",
            "GRANT SELECT ON notes TO reporting",
            "GRANT SELECT (id, body) ON notes TO reporting",
            "GRANT USAGE ON SCHEMA reports TO reporting",
            "GRANT SELECT ON ALL TABLES IN SCHEMA public TO reporting",
            "REVOKE ALL ON notes FROM PUBLIC",
            "ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO reporting",
            "ALTER DEFAULT PRIVILEGES FOR ROLE app REVOKE ALL ON TABLES FROM PUBLIC",
            "SELECT revoke FROM notes",
            "SELECT role, owned FROM notes",
            "SELECT pg_advisory_xact_lock(1)",
            "DO $$ BEGIN PERFORM 1; END $$",
            "CREATE FUNCTION f() RETURNS int AS $$ SELECT 1 $$ LANGUAGE sql",
            "SELECT 'caf\u{e9}' AS name",
        ] {
            assert!(
                postgres_reason(allowed).is_none(),
                "{allowed:?} was refused"
            );
        }
    }

    #[test]
    fn sqlite_refuses_attach_detach_and_vacuum_into() {
        for refused in [
            "ATTACH DATABASE '/tmp/x.sqlite' AS other",
            "attach '/tmp/x.sqlite' as other",
            "SELECT 1; ATTACH '/tmp/x' AS o",
            "DETACH other",
            "VACUUM INTO '/tmp/copy.sqlite'",
            "VACUUM main INTO '/tmp/copy.sqlite'",
            "SELECT * FROM 'notes'",
        ] {
            assert!(sqlite_reason(refused).is_some(), "{refused:?} was allowed");
        }
        for allowed in [
            "VACUUM",
            "SELECT 'attach' FROM notes",
            "INSERT INTO notes (body) VALUES ('ATTACH DATABASE x')",
            "SELECT body FROM notes",
        ] {
            assert!(sqlite_reason(allowed).is_none(), "{allowed:?} was refused");
        }
    }
}
