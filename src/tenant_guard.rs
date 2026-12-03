//! A backstop on MySQL and SQLite tenant connections: statements that reach outside the
//! tenant's own database are refused.
//!
//! **This is a backstop, not a boundary.** On PostgreSQL a connection can't leave its database,
//! so the database enforces the boundary. On MySQL a tenant connection logs in as the template's
//! user, which can reach every database it was granted (every tenant's, with the grant the docs
//! describe), and on SQLite any connection can `ATTACH` any file it can open. This module reads
//! each statement on a tenant connection and refuses the forms that name another database. It
//! can't prove a statement stays inside the tenant's database: a form it doesn't know, a stored
//! routine, or a view defined elsewhere is not seen. Per-tenant database users (planned for 0.2
//! on MySQL) are the boundary.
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
            Driver::Postgres => None,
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

fn sqlite_reason(sql: &str) -> Option<&'static str> {
    if has_unreadable(sql, Dialect::Sqlite) {
        return Some("the statement has something the package can't read");
    }
    if crate::sql::runs_dynamic_sql(sql, Dialect::Sqlite) {
        return Some(DYNAMIC);
    }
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
        return Some("the statement has something the package can't read");
    }
    if crate::sql::runs_dynamic_sql(sql, Dialect::MySql) {
        return Some(DYNAMIC);
    }
    lexings(sql, Dialect::MySql)
        .iter()
        .find_map(|tokens| mysql_tokens_reason(tokens, database, others))
}

fn mysql_tokens_reason(tokens: &[Token], database: &str, others: &Others) -> Option<&'static str> {
    // Statement-level verbs.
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
