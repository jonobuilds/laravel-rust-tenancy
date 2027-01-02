//! The single-database write guard: an allowlist.
//!
//! Inside a tenant scope, a write to a tenant table (one registered by `belongs_to_tenant!`) is
//! allowed only when the guard can positively recognise it as tenant-checked:
//!
//! - **A single-model write.** The model's `creating`, `updating` or `deleting` hook checked the
//!   row and authorised the write. A task holds at most one token, and it authorises only the
//!   task's next statement: every statement takes it, and the statement is allowed only if it's
//!   the token's kind of write to the token's table. Operations the package wraps (`TenantUsers`)
//!   hold a guard object that removes any token left unused when the operation ends.
//! - **A scoped mass update or delete.** The statement's `WHERE` clause has the current tenant's
//!   literal predicate, exactly `table.column = 'key'`, as a whole top-level conjunct (which
//!   `for_tenant()` writes, with the key spelled out), has no top-level `OR`, `XOR`, `BETWEEN` or
//!   (on MySQL) `||`, and (for an update) doesn't assign the tenant column. Top level means
//!   outside parentheses and outside `CASE … END`.
//!
//! Everything else that writes to a tenant table inside a scope is refused: other inserts
//! (`insert`, `insert_get_id`, `upsert`), `truncate`, writes through an alias (or with the
//! table's name used as an alias elsewhere), CTEs that write, and raw SQL in general. Reads
//! (`select`) are allowed. Bound values aren't visible to the guard, which is why `for_tenant()`
//! writes the key as a literal.
//!
//! Everything is decided from one token stream per reading of the connection's
//! [dialect](crate::sql::Dialect) (MySQL is read with and without backslash escapes, and a write
//! must pass both). Before anything else, inside a tenant scope the guard refuses any statement
//! the reader can't read reliably (see `sql::has_opaque_string`), whatever it names: quoting
//! read differently by different server settings, dollar-quoted bodies, executable comments,
//! control characters, bytes outside ASCII outside quotes, `U&` forms, braces, and on SQLite a
//! string where an identifier belongs. On a tenant table it also refuses a statement followed by
//! another in the same call; MySQL modifiers and SQLite conflict clauses on an update
//! (`UPDATE IGNORE`, `UPDATE OR REPLACE`), whose conflict handling can touch another tenant's
//! row; and writes to several tables at once (MySQL's `UPDATE a, b`, `UPDATE a JOIN b`,
//! `DELETE FROM a, b`, `DELETE … USING`). A tenant table counts as named when the statement
//! mentions its name anywhere outside strings and comments, not only where the reader expects a
//! table.
//!
//! On PostgreSQL, [row-level security](crate::rls) has the server check every statement too, and
//! single-database mode is supported with it. Without it, and on MySQL and SQLite, this guard is
//! the only check, and the mode is experimental: no other enforcement is planned.

use laravel::db::Driver;

use crate::models::__TenantTable;
use crate::sql::{
    Dialect, MYSQL_MODIFIERS, SQLITE_CONFLICTS, Token, has_multiple_statements, has_opaque_string,
    identifier, lexings, mentions, table_at,
};
use crate::{TenancyError, tenancy};

/// The kind of single-model write a hook vouched for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteKind {
    Insert,
    Update,
    Delete,
}

/// The guard, run before every query in single-database mode.
///
/// Everything is decided from the statement's tokens, in every reading of the dialect (two on
/// MySQL); a write is allowed only when every reading allows it. Before anything else, a
/// statement the reader can't read reliably is refused, whatever it names.
///
/// Central code isn't restricted, nor is a mismatched scope, which the helpers refuse.
pub(crate) fn check(sql: &str, driver: Driver) -> laravel::Result<()> {
    match tenancy::checked_key() {
        // Re-validated: the guard compares it with an SQL literal, so it must be a key the
        // literal could have been built from.
        Ok(Some(key)) => check_as(crate::TenantKey::parse(key)?.as_str(), sql, driver),
        // A task that outlived its AI stream. It has no tenant any more, so it writes to no
        // tenant's rows: no key is empty.
        Err(error) if matches!(error.downcast_ref(), Some(TenancyError::NoTenant)) => {
            check_as("", sql, driver).map_err(|_| error)
        }
        _ => Ok(()),
    }
}

/// [`check`] for the tenant `key`.
fn check_as(key: &str, sql: &str, driver: Driver) -> laravel::Result<()> {
    let dialect = Dialect::of(driver);
    // Every statement takes the task's token, so a token authorises only the next statement.
    let token = tenancy::take_write_token();
    let tenant_tables: Vec<(String, String)> = inventory::iter::<__TenantTable>
        .into_iter()
        .filter_map(|table| {
            Some((
                table.table.to_ascii_lowercase(),
                table.column?.to_ascii_lowercase(),
            ))
        })
        .filter(|(table, _)| mentions(sql, dialect, table))
        .collect();
    let named = || {
        tenant_tables
            .first()
            .map_or("(none named)", |(table, _)| table)
    };
    // The opaque check comes first: a statement that hides a tenant table (a dollar-quoted `DO`
    // body, a `U&` identifier) must not be waved through as naming none.
    if has_opaque_string(sql, dialect) {
        return refuse(
            named(),
            "it has quoting, comments or characters the guard can't read reliably on this database",
        );
    }
    // Dynamic SQL runs text the guard never reads, whatever the statement itself names (V-3).
    if crate::sql::runs_dynamic_sql(sql, dialect) {
        return refuse(
            named(),
            "`DO`, `PREPARE`, `EXECUTE` and `DEALLOCATE` run SQL the guard can't read",
        );
    }
    if tenant_tables.is_empty() {
        return Ok(());
    }
    if has_multiple_statements(sql, dialect) {
        return refuse(named(), "a call with several statements can't be checked");
    }
    let vouched = token.as_ref().map(|(table, kind)| (table.as_str(), *kind));
    for tokens in lexings(sql, dialect) {
        check_reading(&tokens, dialect, key, &tenant_tables, vouched)?;
    }
    Ok(())
}

/// [`check`] for one reading of the statement.
fn check_reading(
    tokens: &[Token],
    dialect: Dialect,
    key: &str,
    tenant_tables: &[(String, String)],
    vouched: Option<(&str, WriteKind)>,
) -> laravel::Result<()> {
    let first = tenant_tables
        .first()
        .map_or("", |(table, _)| table.as_str());
    let verb = match tokens.first() {
        Some(Token::Word(verb)) => verb.as_str(),
        _ => {
            return refuse(
                first,
                "the guard can't recognise this write as tenant-checked",
            );
        }
    };
    if verb == "select" {
        return Ok(());
    }
    if ambiguous_nesting(tokens) {
        return refuse(
            first,
            "`CASE` or `END` is used as a name, or doesn't balance, so the guard can't read the nesting",
        );
    }
    let depths = depths(tokens);
    let target = target_of(tokens, dialect);
    if target.as_ref().is_some_and(|target| target.multi) {
        return refuse(first, "a write to several tables can't be checked");
    }
    let tenant_target = target.as_ref().and_then(|target| {
        tenant_tables
            .iter()
            .find(|(table, _)| *table == target.name)
    });
    let Some((table, column)) = tenant_target else {
        // A write whose target the guard can't read, or a statement that only reads tenant
        // tables while writing elsewhere (such as `insert into other select … from posts`). The
        // target must be a plain, un-aliased table. On MySQL an update joined to other tables
        // writes to all of them, and `DELETE … USING` deletes through aliases, so only the
        // plain forms count as writing elsewhere.
        let writes_elsewhere = target.as_ref().is_some_and(|target| {
            !target.modified
                && !target.aliased
                && !used_as_alias(tokens, &target.name, target.index)
                && (dialect != Dialect::MySql
                    || match verb {
                        "update" => target.set_follows,
                        "delete" => !tokens.contains(&Token::Word("using".into())),
                        _ => true,
                    })
        });
        return match verb {
            "insert" | "update" | "delete" if writes_elsewhere => Ok(()),
            _ => refuse(
                first,
                "the guard can't recognise this write as tenant-checked",
            ),
        };
    };

    let target = target.as_ref().expect("matched above");
    if target.only || target.star {
        return refuse(
            table,
            "`ONLY` and `table*` writes to a tenant table can't be checked",
        );
    }
    if target.modified {
        return refuse(
            table,
            "modifiers and conflict clauses such as `IGNORE` or `OR REPLACE` can't be checked",
        );
    }
    if target.aliased || used_as_alias(tokens, table, target.index) {
        return refuse(
            table,
            "writes through a table alias, or with the table's name used as an alias, can't be checked",
        );
    }
    let statement = Statement {
        tokens,
        depths: &depths,
        target_end: target.end,
        set_follows: target.set_follows,
        dialect,
        key,
        only_table: only_table(tokens, &depths, target, dialect),
        vouched,
    };
    check_write(verb, table, column, &statement)
}

/// A statement that writes to a tenant table, as the guard reads it.
struct Statement<'a> {
    /// The statement's tokens, in one reading of its dialect.
    tokens: &'a [Token],
    /// Each token's nesting depth: parentheses and `CASE … END`.
    depths: &'a [usize],
    /// The index after the target table.
    target_end: usize,
    /// For an update: whether `SET` follows the table directly (no alias).
    set_follows: bool,
    /// The connection's dialect.
    dialect: Dialect,
    /// The current tenant's validated key.
    key: &'a str,
    /// Whether the statement names no table but its target.
    only_table: bool,
    /// The write this task's token authorised, if it held one.
    vouched: Option<(&'a str, WriteKind)>,
}

fn refuse(table: &str, reason: &'static str) -> laravel::Result<()> {
    Err(TenancyError::UncheckedTenantWrite {
        table: table.to_owned(),
        reason,
    }
    .into_error())
}

/// Allow `statement`, a `verb` writing to tenant table `table` with tenant column `column`, only
/// when it's recognised as tenant-checked.
fn check_write(
    verb: &str,
    table: &str,
    column: &str,
    statement: &Statement<'_>,
) -> laravel::Result<()> {
    let vouched = |kind| statement.vouched == Some((table, kind));
    let scoped = || is_scoped(statement, table, column);
    match verb {
        "insert" if vouched(WriteKind::Insert) => Ok(()),
        "insert" => refuse(
            table,
            "only model creates are allowed; use `insert_for_tenant` or `upsert_for_tenant`",
        ),
        "update" if vouched(WriteKind::Update) => Ok(()),
        "update" if !statement.set_follows => {
            refuse(table, "updates through a table alias can't be checked")
        }
        "update" => match assignments(statement) {
            Assignments::Unreadable => refuse(
                table,
                "row assignments such as `SET (a, b) = (…)`, and assignments the guard can't read, can't be checked",
            ),
            Assignments::Columns(columns) if columns.iter().any(|name| name == column) => {
                refuse(table, "it sets the tenant column")
            }
            Assignments::Columns(_) if scoped() => Ok(()),
            Assignments::Columns(_) => {
                refuse(table, "a mass update must start from `for_tenant()`")
            }
        },
        "delete" if vouched(WriteKind::Delete) || scoped() => Ok(()),
        "delete" => refuse(table, "a mass delete must start from `for_tenant()`"),
        "truncate" => refuse(table, "truncate removes every tenant's rows"),
        _ => refuse(
            table,
            "the guard can't recognise this write as tenant-checked",
        ),
    }
}

/// Whether the words `case` and `end` might be names rather than the keywords [`depths`] counts
/// (V-1): next to a `.` (`posts.end`, `end.x`), after `AS` (an alias), or after `@` or `:` (a
/// variable or parameter the lexer didn't take whole), or whether parentheses and `CASE … END`
/// don't nest properly (an `end` that closes no `case`, a `)` that closes a `case`, or something
/// left open at the end). A name spelled like either word can then hide a top-level `OR` or lift
/// a `CASE` branch's `AND`s to the top level, so such a write is refused.
fn ambiguous_nesting(tokens: &[Token]) -> bool {
    let is_keyword =
        |token: &Token| matches!(token, Token::Word(word) if word == "case" || word == "end");
    let mut open = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if is_keyword(token) {
            let before = index.checked_sub(1).and_then(|index| tokens.get(index));
            let after = tokens.get(index + 1);
            let named = matches!(before, Some(Token::Punct('.' | '@' | ':' | '$')))
                || matches!(before, Some(Token::Word(word)) if word == "as")
                || matches!(after, Some(Token::Punct('.')));
            if named {
                return true;
            }
        }
        match token {
            Token::Punct('(') => open.push('('),
            Token::Word(word) if word == "case" => open.push('c'),
            Token::Punct(')') if open.pop() != Some('(') => return true,
            Token::Word(word) if word == "end" && open.pop() != Some('c') => return true,
            _ => {}
        }
    }
    !open.is_empty()
}

/// Each token's nesting depth. Parentheses nest, and so does `CASE … END`, whose `AND`s and `OR`s
/// belong to its branches, not to the clause around it. An opening token is at the outer depth,
/// a closing one at the inner.
fn depths(tokens: &[Token]) -> Vec<usize> {
    let mut depth = 0_usize;
    tokens
        .iter()
        .map(|token| match token {
            Token::Punct('(') => {
                depth += 1;
                depth - 1
            }
            Token::Word(word) if word == "case" => {
                depth += 1;
                depth - 1
            }
            Token::Punct(')') => {
                let inner = depth;
                depth = depth.saturating_sub(1);
                inner
            }
            Token::Word(word) if word == "end" => {
                let inner = depth;
                depth = depth.saturating_sub(1);
                inner
            }
            _ => depth,
        })
        .collect()
}

/// The table an `insert into`, `update` or `delete from` writes to, as the lexer reads it.
#[derive(Debug, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts the guard reads off one statement"
)]
struct Target {
    /// The table, without schema or quotes, in lower case.
    name: String,
    /// The index of the table's name (its last part) in the tokens.
    index: usize,
    /// The index after the table, its `*` and MySQL's `.*`.
    end: usize,
    /// `UPDATE ONLY` or `DELETE FROM ONLY`.
    only: bool,
    /// `name*`, which includes inheriting tables.
    star: bool,
    /// For an update: whether `SET` follows the table directly (no alias).
    set_follows: bool,
    /// A MySQL modifier (`LOW_PRIORITY`, `IGNORE`, …) or an SQLite conflict clause
    /// (`OR REPLACE`, …) before the table.
    modified: bool,
    /// Another table follows the target in a comma list, as in MySQL's `UPDATE a, b` or
    /// `DELETE FROM a, b USING …`, which write to every table listed.
    multi: bool,
    /// An alias follows the table, with or without `AS`.
    aliased: bool,
}

fn target_of(tokens: &[Token], dialect: Dialect) -> Option<Target> {
    let word = |index: usize, expected: &str| matches!(tokens.get(index), Some(Token::Word(word)) if word == expected);
    let mut index = match tokens.first()? {
        Token::Word(verb) if verb == "insert" && word(1, "into") => 2,
        Token::Word(verb) if verb == "delete" && word(1, "from") => 2,
        Token::Word(verb) if verb == "update" => 1,
        _ => return None,
    };
    let mut modified = false;
    loop {
        match tokens.get(index) {
            Some(Token::Word(word))
                if dialect == Dialect::MySql && MYSQL_MODIFIERS.contains(&word.as_str()) =>
            {
                modified = true;
                index += 1;
            }
            Some(Token::Word(or))
                if dialect == Dialect::Sqlite
                    && or == "or"
                    && matches!(tokens.get(index + 1), Some(Token::Word(conflict)) if SQLITE_CONFLICTS.contains(&conflict.as_str())) =>
            {
                modified = true;
                index += 2;
            }
            _ => break,
        }
    }
    let only = word(index, "only");
    if only {
        index += 1;
    }
    let (name, mut index) = table_at(tokens, index)?;
    let name_index = index - 1;
    let star = tokens.get(index) == Some(&Token::Punct('*'));
    if star {
        index += 1;
    }
    // MySQL's `DELETE FROM t.* USING …`.
    if tokens.get(index) == Some(&Token::Punct('.'))
        && tokens.get(index + 1) == Some(&Token::Punct('*'))
    {
        index += 2;
    }
    let aliased = word(index, "as")
        || tokens
            .get(index)
            .is_some_and(|token| identifier(token).is_some());
    Some(Target {
        name,
        index: name_index,
        end: index,
        only,
        star,
        set_follows: word(index, "set"),
        modified,
        multi: tokens.get(index) == Some(&Token::Punct(',')),
        aliased,
    })
}

/// Whether `name` is defined as an alias anywhere but at `target`: after `AS`, after a closing
/// parenthesis (a subquery's alias), or after another name (`comments posts`). A qualified
/// reference (`posts.id`) isn't a definition.
fn used_as_alias(tokens: &[Token], name: &str, target: usize) -> bool {
    tokens.iter().enumerate().any(|(index, token)| {
        if index == target || identifier(token).as_deref() != Some(name) {
            return false;
        }
        if tokens.get(index + 1) == Some(&Token::Punct('.')) {
            return false;
        }
        let Some(before) = index.checked_sub(1).map(|before| &tokens[before]) else {
            return false;
        };
        let after_a_name = identifier(before).is_some()
            && index
                .checked_sub(2)
                .is_none_or(|two| tokens[two] != Token::Punct('.'));
        *before == Token::Word("as".into()) || *before == Token::Punct(')') || after_a_name
    })
}

/// Whether the statement names no table but its target, so an unqualified tenant column can
/// only be the target's: no `JOIN`, no `USING`, no `FROM` after an update's `SET`, and the
/// reader finds one table.
fn only_table(tokens: &[Token], depths: &[usize], target: &Target, dialect: Dialect) -> bool {
    let top_level_from = tokens
        .iter()
        .zip(depths)
        .skip(target.end)
        .any(|(token, depth)| *depth == 0 && *token == Token::Word("from".into()));
    let joins = tokens
        .iter()
        .any(|token| matches!(token, Token::Word(word) if word == "join" || word == "using"));
    !top_level_from && !joins && referenced_tables_of(tokens, dialect).len() == 1
}

/// The tables the reader finds in `tokens`.
fn referenced_tables_of(tokens: &[Token], dialect: Dialect) -> Vec<String> {
    let mut tables = Vec::new();
    crate::sql::collect_tables(tokens, dialect, &mut tables);
    tables.sort();
    tables.dedup();
    tables
}

/// The index of the first token at depth 0 from `from` on that is one of `words` (or `;`).
fn top_level(tokens: &[Token], depths: &[usize], from: usize, words: &[&str]) -> Option<usize> {
    (from..tokens.len()).find(|&index| {
        depths[index] == 0
            && match &tokens[index] {
                Token::Word(word) => words.contains(&word.as_str()),
                Token::Punct(';') => true,
                _ => false,
            }
    })
}

/// What an update's `SET` clause assigns.
#[derive(Debug, PartialEq, Eq)]
enum Assignments {
    /// The columns assigned, by their last name part, in lower case.
    Columns(Vec<String>),
    /// A row assignment (`SET (a, b) = …`), no readable `SET`, or a target that isn't a name.
    Unreadable,
}

fn assignments(statement: &Statement<'_>) -> Assignments {
    let (tokens, depths) = (statement.tokens, statement.depths);
    let Some(set) = top_level(tokens, depths, statement.target_end, &["set"]) else {
        return Assignments::Unreadable;
    };
    if tokens[set] != Token::Word("set".into()) {
        return Assignments::Unreadable;
    }
    let end = top_level(
        tokens,
        depths,
        set + 1,
        &["where", "returning", "from", "order", "limit"],
    )
    .unwrap_or(tokens.len());
    let mut columns = Vec::new();
    let mut start = set + 1;
    while start < end {
        let stop = (start..end)
            .find(|&index| depths[index] == 0 && tokens[index] == Token::Punct(','))
            .unwrap_or(end);
        let assignment = &tokens[start..stop];
        // The target: names joined by `.`, up to `=` (or MySQL's `:=`).
        let equals = assignment
            .iter()
            .position(|token| *token == Token::Punct('='))
            .unwrap_or(assignment.len());
        let mut lhs = &assignment[..equals];
        if statement.dialect == Dialect::MySql && lhs.last() == Some(&Token::Punct(':')) {
            lhs = &lhs[..lhs.len() - 1];
        }
        let readable = !lhs.is_empty()
            && lhs.iter().enumerate().all(|(index, token)| {
                if index % 2 == 0 {
                    matches!(token, Token::Word(_) | Token::Quoted(_))
                } else {
                    *token == Token::Punct('.')
                }
            })
            && lhs.len() % 2 == 1;
        if !readable || equals == assignment.len() {
            return Assignments::Unreadable;
        }
        match &lhs[lhs.len() - 1] {
            Token::Word(name) => columns.push(name.clone()),
            Token::Quoted(name) => columns.push(name.to_ascii_lowercase()),
            _ => return Assignments::Unreadable,
        }
        start = stop + 1;
    }
    if columns.is_empty() {
        Assignments::Unreadable
    } else {
        Assignments::Columns(columns)
    }
}

/// Whether the statement's `WHERE` clause has the current tenant's literal predicate,
/// `table.column = 'key'`, as a whole top-level conjunct, and no top-level `OR`, `XOR`,
/// `BETWEEN` or (on MySQL) `||`. Top level is outside parentheses and `CASE … END`. An
/// unqualified column counts only when the statement names no other table.
fn is_scoped(statement: &Statement<'_>, table: &str, column: &str) -> bool {
    let (tokens, depths) = (statement.tokens, statement.depths);
    let Some(filter) = top_level(tokens, depths, statement.target_end, &["where"]) else {
        return false;
    };
    if tokens[filter] != Token::Word("where".into()) {
        return false;
    }
    let end = top_level(tokens, depths, filter + 1, &["returning", "order", "limit"])
        .unwrap_or(tokens.len());
    let clause = filter + 1..end;
    let mysql = statement.dialect == Dialect::MySql;
    let disjunction = clause.clone().any(|index| {
        depths[index] == 0
            && match &tokens[index] {
                Token::Word(word) => matches!(word.as_str(), "or" | "xor" | "between"),
                Token::Punct('|') => mysql && tokens.get(index + 1) == Some(&Token::Punct('|')),
                _ => false,
            }
    });
    if disjunction {
        return false;
    }
    // Split on top-level `AND` (and MySQL's `&&`).
    let mut conjuncts = Vec::new();
    let mut start = clause.start;
    let mut index = clause.start;
    while index < end {
        let and = depths[index] == 0
            && (tokens[index] == Token::Word("and".into())
                || (mysql
                    && tokens[index] == Token::Punct('&')
                    && tokens.get(index + 1) == Some(&Token::Punct('&'))));
        if and {
            conjuncts.push(&tokens[start..index]);
            index += if tokens[index] == Token::Punct('&') {
                2
            } else {
                1
            };
            start = index;
        } else {
            index += 1;
        }
    }
    conjuncts.push(&tokens[start..end]);
    conjuncts
        .iter()
        .any(|conjunct| is_predicate(conjunct, table, column, statement))
}

/// Whether `conjunct` is exactly `table.column = 'key'`, or `column = 'key'` when the statement
/// names no other table, possibly in one pair of parentheses. Quoted names compare exactly on
/// PostgreSQL (which keeps their case) and without regard to ASCII case elsewhere.
fn is_predicate(conjunct: &[Token], table: &str, column: &str, statement: &Statement<'_>) -> bool {
    let mut conjunct = conjunct;
    if conjunct.first() == Some(&Token::Punct('('))
        && conjunct.last() == Some(&Token::Punct(')'))
        && depths(conjunct)[1..conjunct.len() - 1]
            .iter()
            .all(|depth| *depth > 0)
    {
        conjunct = &conjunct[1..conjunct.len() - 1];
    }
    let is = |token: &Token, expected: &str| match token {
        Token::Word(word) => word == expected,
        Token::Quoted(quoted) if statement.dialect == Dialect::Postgres => quoted == expected,
        Token::Quoted(quoted) => quoted.eq_ignore_ascii_case(expected),
        _ => false,
    };
    let literal = |token: &Token| matches!(token, Token::Str(content) if content == statement.key);
    match conjunct {
        [qualifier, Token::Punct('.'), name, Token::Punct('='), value] => {
            is(qualifier, table) && is(name, column) && literal(value)
        }
        [name, Token::Punct('='), value] => {
            statement.only_table && is(name, column) && literal(value)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PG: Dialect = Dialect::Postgres;
    const MY: Dialect = Dialect::MySql;
    const LITE: Dialect = Dialect::Sqlite;

    /// Run `read` on `sql` as an update or delete of `posts` by tenant `acme`, in each reading.
    fn with_statement<R>(
        sql: &str,
        dialect: Dialect,
        read: impl Fn(&Statement<'_>) -> R,
    ) -> Vec<R> {
        lexings(sql, dialect)
            .iter()
            .map(|tokens| {
                let depths = depths(tokens);
                let target = super::target_of(tokens, dialect).expect("a target");
                read(&Statement {
                    tokens,
                    depths: &depths,
                    target_end: target.end,
                    set_follows: target.set_follows,
                    dialect,
                    key: "acme",
                    only_table: true,
                    vouched: None,
                })
            })
            .collect()
    }

    fn scoped_in(sql: &str, dialect: Dialect) -> bool {
        with_statement(sql, dialect, |statement| {
            is_scoped(statement, "posts", "tenant_id")
        })
        .into_iter()
        .all(|scoped| scoped)
    }

    fn scoped(sql: &str) -> bool {
        scoped_in(sql, PG)
    }

    fn target_in(sql: &str, dialect: Dialect) -> Option<Target> {
        super::target_of(&crate::sql::tokens(sql, dialect), dialect)
    }

    fn target_of(sql: &str) -> Option<Target> {
        target_in(sql, PG)
    }

    /// Whether the update assigns `column`, or can't be read (which the guard treats the same).
    fn assigns_column_in(sql: &str, column: &str, dialect: Dialect) -> bool {
        with_statement(sql, dialect, |statement| match assignments(statement) {
            Assignments::Unreadable => true,
            Assignments::Columns(columns) => columns.iter().any(|name| name == column),
        })
        .into_iter()
        .any(|assigns| assigns)
    }

    fn assigns_column(sql: &str, column: &str) -> bool {
        assigns_column_in(sql, column, PG)
    }

    fn unreadable_assignments(sql: &str) -> bool {
        with_statement(sql, PG, |statement| {
            assignments(statement) == Assignments::Unreadable
        })[0]
    }

    #[test]
    fn recognises_the_scoped_predicate() {
        assert!(scoped(
            "update \"posts\" set \"title\" = $1 where posts.tenant_id = 'acme'"
        ));
        assert!(scoped(
            "delete from \"posts\" where (posts.tenant_id = 'acme') and (\"posts\".\"slug\" = $1 or \"posts\".\"slug\" = $2)"
        ));
        assert!(scoped(
            "delete from \"posts\" where \"posts\".\"slug\" = $1 and (posts.tenant_id = 'acme')"
        ));
        assert!(scoped(
            "update posts set title = $1\n   where posts.tenant_id = 'acme'"
        ));
        assert!(scoped(
            "delete from posts where \"posts\".\"tenant_id\" = 'acme'"
        ));
    }

    #[test]
    fn rejects_anything_else() {
        assert!(!scoped(
            "update \"posts\" set \"title\" = $1 where \"posts\".\"tenant_id\" = $2"
        ));
        assert!(!scoped(
            "update posts set title = $1 where posts.tenant_id = 'acme' or 1 = 1"
        ));
        assert!(!scoped(
            "update posts set title = $1 where posts.tenant_id = 'Acme'"
        ));
        assert!(!scoped(
            "update posts set title = $1 where posts.tenant_id = 'acme2'"
        ));
        assert!(!scoped("update posts set title = $1"));
        assert!(!scoped(
            "update posts set title = 'x where posts.tenant_id = ''acme'''"
        ));
        // PostgreSQL keeps the case of a quoted name: `"POSTS"` isn't `posts`.
        assert!(!scoped(
            "delete from posts where \"POSTS\".tenant_id = 'acme'"
        ));
    }

    /// REVIEW-2 unverified suspicion: schema-qualified tables and `case` expressions. Each is
    /// either recognised correctly or refused; none is let through unscoped.
    #[test]
    fn schema_qualified_tables_and_case_expressions_fail_closed() {
        // A schema-qualified target is the same tenant table.
        assert_eq!(
            target_of("update \"public\".\"posts\" set x = 1").map(|target| target.name),
            Some("posts".into())
        );
        // A schema-qualified predicate isn't recognised: refused (a false positive, not a hole).
        assert!(!scoped(
            "update public.posts set title = $1 where public.posts.tenant_id = 'acme'"
        ));
        // A `case` in `SET` doesn't hide the `WHERE`, and the predicate is still required.
        assert!(scoped(
            "update posts set title = case when id = 1 then $1 else title end where posts.tenant_id = 'acme'"
        ));
        assert!(!scoped(
            "update posts set title = case when posts.tenant_id = 'acme' then $1 end"
        ));
        // A `case` or `not` wrapping the predicate in `WHERE` isn't a top-level conjunct.
        assert!(!scoped(
            "delete from posts where case when 1 = 1 then true else posts.tenant_id = 'acme' end"
        ));
        assert!(!scoped(
            "delete from posts where not posts.tenant_id = 'acme'"
        ));
        assert!(!scoped(
            "delete from posts where posts.tenant_id = 'acme' = false"
        ));
        assert!(!scoped(
            "delete from posts where (posts.tenant_id = 'acme' or true)"
        ));
        // A `case` in `SET` that assigns the tenant column is still an assignment.
        assert!(assigns_column(
            "update posts set tenant_id = case when id = 1 then 'globex' end where x",
            "tenant_id"
        ));
    }

    /// REVIEW-4 R4-1: `CASE … END` nests like parentheses, so its `AND`s don't split the clause.
    #[test]
    fn a_case_expression_is_one_group() {
        for dialect in [PG, MY, LITE] {
            assert!(!scoped_in(
                "delete from posts where case when false then true and posts.tenant_id = 'acme' and true else true end",
                dialect
            ));
            assert!(scoped_in(
                "delete from posts where case when x then 1 else 0 end = 1 and posts.tenant_id = 'acme'",
                dialect
            ));
        }
    }

    fn name(sql: &str) -> Option<String> {
        target_of(sql).map(|target| target.name)
    }

    #[test]
    fn reads_targets_aliases_and_assignments() {
        assert_eq!(
            name("insert into \"posts\" (\"a\") values ($1)").as_deref(),
            Some("posts")
        );
        assert_eq!(
            name("UPDATE public.posts SET x = 1").as_deref(),
            Some("posts")
        );
        assert_eq!(
            name("delete from \"posts\" where 1 = 1").as_deref(),
            Some("posts")
        );
        assert_eq!(
            name("delete from\"posts\" where 1 = 1").as_deref(),
            Some("posts")
        );
        assert_eq!(
            name("update/* x */posts set x = 1").as_deref(),
            Some("posts")
        );
        let set_follows = |sql| target_of(sql).unwrap().set_follows;
        assert!(!set_follows("update \"posts\" as \"p\" set \"title\" = $1"));
        assert!(!set_follows("update posts p set title = $1"));
        assert!(set_follows("update \"posts\" set \"title\" = $1"));
        let aliased = |sql| target_of(sql).unwrap().aliased;
        assert!(aliased("delete from posts as p where p.id > 0"));
        assert!(aliased("delete from posts p where p.id > 0"));
        assert!(!aliased("delete from posts where id > 0"));
        assert!(!aliased("delete from posts using comments where x"));
        assert!(assigns_column(
            "update posts set title = $1, tenant_id = $2 where x",
            "tenant_id"
        ));
        assert!(!assigns_column(
            "update posts set title = $1 where tenant_id = $2",
            "tenant_id"
        ));
        assert!(!assigns_column(
            "update posts set title = case when tenant_id = $1 then $2 end where x",
            "tenant_id"
        ));
    }

    /// REVIEW-4 R4-2: the target's name used as an alias elsewhere.
    #[test]
    fn the_target_name_as_an_alias_is_found() {
        let tokens = crate::sql::tokens(
            "delete from posts as p using (select 'a' as tenant_id) as posts where x",
            PG,
        );
        let target = super::target_of(&tokens, PG).unwrap();
        assert!(used_as_alias(&tokens, "posts", target.index));
        for sql in [
            "update posts set a = 1 from (select 1) posts where x",
            "update posts set a = 1 from comments posts where x",
        ] {
            let tokens = crate::sql::tokens(sql, LITE);
            let target = super::target_of(&tokens, LITE).unwrap();
            assert!(used_as_alias(&tokens, "posts", target.index), "{sql}");
        }
        let tokens = crate::sql::tokens(
            "delete from posts where posts.id in (select posts.id from posts)",
            PG,
        );
        let target = super::target_of(&tokens, PG).unwrap();
        assert!(!used_as_alias(&tokens, "posts", target.index));
    }

    /// REVIEW-3 R3-3: `ONLY`, `table*`, row assignments and comments.
    #[test]
    fn reads_only_star_row_assignments_and_comments() {
        let target = |sql| target_of(sql).unwrap();
        assert!(target("UPDATE ONLY posts SET tenant_id = 'b' WHERE id = 1").only);
        assert!(target("DELETE FROM ONLY posts WHERE tenant_id = 'a'").only);
        assert!(target("delete from posts* where x").star);
        assert!(!target("delete from posts where x").only);
        assert!(unreadable_assignments(
            "UPDATE posts SET (title, tenant_id) = ('x', 'a') WHERE posts.tenant_id = 'b'"
        ));
        assert!(unreadable_assignments(
            "update posts set title = 'x', (slug, tenant_id) = ('y', 'a') where x"
        ));
        assert!(!unreadable_assignments(
            "update posts set title = coalesce($1, 'x') where x"
        ));
        // A predicate inside a comment isn't there.
        assert!(!scoped(
            "DELETE FROM posts WHERE true /* and posts.tenant_id = 'acme' and */"
        ));
        assert!(!scoped(
            "DELETE FROM posts WHERE true -- and posts.tenant_id = 'acme'\n"
        ));
    }

    /// REVIEW-4 R4-3: PostgreSQL ends a `--` comment at a carriage return; SQLite doesn't.
    #[test]
    fn a_carriage_return_ends_a_comment_on_postgres_only() {
        let sql = "delete from posts where posts.tenant_id = 'acme' -- x\r or true";
        assert!(!scoped_in(sql, PG));
        assert!(scoped_in(sql, LITE));
        assert!(assigns_column(
            "update posts set title = 'x' -- \r , tenant_id = 'b'\n where posts.tenant_id = 'acme'",
            "tenant_id"
        ));
    }

    /// Found while adding MySQL: the old `OR` check looked for the text ` or `, and split
    /// conjuncts on `AND` even inside `BETWEEN … AND …`. Both hold on every dialect.
    #[test]
    fn disjunctions_and_between_are_read_from_tokens() {
        for dialect in [PG, MY, LITE] {
            for sql in [
                "update posts set title = 'x' where posts.tenant_id = 'acme' and true OR(true)",
                "update posts set title = 'x' where (1 = 1)or(1 = 1) and posts.tenant_id = 'acme'",
                "update posts set title = 'x' where views between -1 and posts.tenant_id = 'acme'",
                "update posts set title = 'x' where posts.tenant_id = 'acme' and true xor true",
            ] {
                assert!(!scoped_in(sql, dialect), "{dialect:?}: {sql}");
            }
            assert!(scoped_in(
                "update posts set title = 'x' where posts.tenant_id = 'acme' and (views between 1 and 2)",
                dialect
            ));
        }
        // `||` is `OR` on MySQL, and concatenation elsewhere.
        let pipes = "update posts set title = 'x' where posts.tenant_id = 'acme' and 1 || 1";
        assert!(!scoped_in(pipes, MY));
        assert!(scoped_in(pipes, PG));
    }

    #[test]
    fn each_dialect_quotes_the_predicate_its_own_way() {
        assert!(scoped_in(
            "update `posts` set `title` = ? where posts.tenant_id = 'acme'",
            MY
        ));
        assert!(scoped_in(
            "delete from `posts` where `posts`.`tenant_id` = 'acme'",
            MY
        ));
        assert!(scoped_in(
            "delete from [posts] where [posts].[tenant_id] = 'acme'",
            LITE
        ));
        // A backtick-quoted `(` or `'` doesn't confuse the top-level reading on MySQL.
        assert!(!scoped_in(
            "delete from posts where `a(` = 1 or posts.tenant_id = 'acme'",
            MY
        ));
        assert!(!scoped_in(
            "delete from posts where `a'` = 1 or posts.tenant_id = 'acme'",
            MY
        ));
    }

    #[test]
    fn modifiers_and_several_targets_are_read() {
        let target = |sql, dialect| target_in(sql, dialect).unwrap();
        assert!(target("update low_priority ignore posts set a = 1", MY).modified);
        assert_eq!(target("update ignore posts set a = 1", MY).name, "posts");
        assert!(target("update or replace posts set a = 1", LITE).modified);
        assert!(target("update posts, comments set a = 1", MY).multi);
        assert!(target("delete from posts, comments using posts join comments", MY).multi);
        assert!(!target("delete from posts.* using posts", MY).multi);
        assert!(assigns_column_in(
            "update posts set tenant_id := 'x' where y",
            "tenant_id",
            MY
        ));
        assert!(assigns_column_in(
            "update posts set `tenant_id` = 'x' where y",
            "tenant_id",
            MY
        ));
        assert!(assigns_column_in(
            "update posts set title = 'x', tenant_id = 'y' order by id limit 1",
            "tenant_id",
            MY
        ));
    }

    /// REVIEW-4 R4-4 to R4-6: spellings the guard can't read are opaque, and nothing panics.
    #[test]
    fn unreadable_spellings_are_opaque_and_nothing_panics() {
        for (sql, dialect) in [
            ("DELETE FROM U&\"\\0070osts\"", PG),
            (
                "UPDATE posts SET U&\"tenant\\005fid\" = 'b' WHERE posts.tenant_id = 'a'",
                PG,
            ),
            (
                "UPDATE posts SET `tenant_\u{130}d` = 'b' WHERE posts.tenant_id = 'a'",
                MY,
            ),
            (
                "UPDATE posts SET 'tenant_id' = 'b' WHERE posts.tenant_id = 'a'",
                LITE,
            ),
            (
                "DELETE FROM posts WHERE (title || $\u{e9}$) and posts.tenant_id = 'a' and ($\u{e9}$ <> 'x')",
                PG,
            ),
            ("DO $$ BEGIN DELETE FROM posts; END $$", PG),
            ("/*!99999 select 1 from dual where */ DELETE FROM posts", MY),
            (
                "UPDATE posts SET ann\u{e9}e = 2026 WHERE posts.tenant_id = 'a'",
                PG,
            ),
            ("SELECT 0or 1", PG),
            ("SELECT * FROM {OJ posts}", MY),
            ("DELETE FROM\x0bposts", PG),
        ] {
            assert!(
                crate::sql::has_opaque_string(sql, dialect),
                "{dialect:?}: {sql:?} wasn't opaque"
            );
        }
        // MySQL ends `--` with any control character after it, DEL included, as the server does:
        // the predicate is in the comment, so the delete isn't scoped.
        assert!(!scoped_in(
            "DELETE FROM posts WHERE 1 --\x7f AND posts.tenant_id = 'acme'",
            MY
        ));
        // Every suffix of a statement full of multi-byte characters lexes without panicking.
        let sql = "UPDATE posts SET année = 'é' WHERE posts.tenant_id = 'a' -- é\r\n/* é */ AND é";
        for dialect in [PG, MY, LITE] {
            for (offset, _) in sql.char_indices() {
                let _ = lexings(&sql[offset..], dialect);
                let _ = crate::sql::has_opaque_string(&sql[offset..], dialect);
            }
        }
    }

    fn ambiguous(sql: &str, dialect: Dialect) -> bool {
        lexings(sql, dialect)
            .iter()
            .any(|tokens| ambiguous_nesting(tokens))
    }

    #[test]
    fn case_and_end_as_names_are_ambiguous() {
        for (sql, dialect) in [
            (
                "UPDATE posts SET a = 1 FROM (SELECT 1 AS x) AS end WHERE end.x = 1",
                LITE,
            ),
            (
                "UPDATE posts SET a = 1 FROM (SELECT 1 AS x) end WHERE 1",
                LITE,
            ),
            (
                "UPDATE posts SET a = 1 WHERE posts.case IS NULL OR 1 = 1",
                PG,
            ),
            ("DELETE FROM posts WHERE posts.end = 1", MY),
            ("DELETE FROM posts WHERE end = 1", MY),
            ("DELETE FROM posts WHERE CASE WHEN a THEN b", PG),
            ("DELETE FROM posts WHERE (CASE WHEN a THEN b) END", PG),
            ("DELETE FROM posts WHERE a = 1)", PG),
        ] {
            assert!(ambiguous(sql, dialect), "{dialect:?}: {sql}");
        }
        for (sql, dialect) in [
            (
                "DELETE FROM posts WHERE posts.tenant_id = 'a' AND CASE WHEN b THEN 1 ELSE 0 END = 1",
                PG,
            ),
            (
                "DELETE FROM posts WHERE posts.tenant_id = 'a' AND (CASE WHEN (b) THEN 1 END) = 1",
                MY,
            ),
            (
                "DELETE FROM posts WHERE posts.tenant_id = 'a' AND @case IS NULL",
                MY,
            ),
            (
                "DELETE FROM posts WHERE posts.tenant_id = 'a' AND \"end\" = 1",
                PG,
            ),
        ] {
            assert!(!ambiguous(sql, dialect), "{dialect:?}: {sql}");
        }
    }

    #[test]
    fn mysql_variables_are_one_literal() {
        for sql in ["@case", "@@case", "@end", "@@session"] {
            assert_eq!(crate::sql::tokens(sql, MY), vec![Token::Literal], "{sql}");
        }
    }
}
