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
//!   literal predicate as a top-level conjunct (which `for_tenant()` writes, with the key spelled
//!   out), has no top-level `OR`, and (for an update) doesn't assign the tenant column.
//!
//! Everything else that writes to a tenant table inside a scope is refused: other inserts
//! (`insert`, `insert_get_id`, `upsert`), `truncate`, updates through an alias, CTEs that write,
//! and raw SQL in general. Reads (`select`) are allowed. Bound values aren't visible to the
//! guard, which is why `for_tenant()` writes the key as a literal. The whitespace in a statement
//! is normalised before matching.
//!
//! The statement is read in its connection's [dialect](crate::sql::Dialect). On every driver the
//! guard also refuses, on a tenant table: a statement followed by another in the same call; a
//! statement with anything the reader can't read reliably (see `sql::has_opaque_string`), even a
//! model write; MySQL modifiers and SQLite conflict clauses on an update (`UPDATE IGNORE`,
//! `UPDATE OR REPLACE`), whose conflict handling can touch another tenant's row; and writes to
//! several tables at once (MySQL's `UPDATE a, b`, `UPDATE a JOIN b`, `DELETE FROM a, b`). A
//! tenant table counts as named when the statement mentions its name anywhere outside strings
//! and comments, not only where the reader expects a table.
//!
//! Single-database mode stays experimental. On PostgreSQL, row-level security is planned for 0.2;
//! on MySQL and SQLite this guard is the only check, and no database-enforced isolation is
//! planned.

use laravel::db::Driver;

use crate::models::__TenantTable;
use crate::sql::{
    Dialect, MYSQL_MODIFIERS, SQLITE_CONFLICTS, Token, bare_identifier, has_multiple_statements,
    has_opaque_string, mentions, normalise, referenced_tables, strip_comments, table_at, tokens,
};
use crate::{TenancyError, tenancy};

/// The kind of single-model write a hook vouched for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteKind {
    Insert,
    Update,
    Delete,
}

/// The current tenant's key, re-validated: the guard compares it with an SQL literal, so it must
/// be a key the literal could have been built from. `None` for central code, which isn't
/// restricted, and for a mismatched scope, which the helpers refuse.
fn scope_key() -> laravel::Result<Option<crate::TenantKey>> {
    match tenancy::checked_key() {
        Ok(Some(key)) => crate::TenantKey::parse(key).map(Some),
        _ => Ok(None),
    }
}

/// The guard, run before every query in single-database mode.
pub(crate) fn check(sql: &str, driver: Driver) -> laravel::Result<()> {
    let Some(key) = scope_key()? else {
        return Ok(());
    };
    let key = key.as_str();
    let dialect = Dialect::of(driver);
    // Every statement takes the task's token, so a token authorises only the next statement.
    let token = tenancy::take_write_token();
    let normalised = normalise(sql, dialect);
    let referenced = referenced_tables(sql, dialect);
    let tenant_tables: Vec<(String, String)> = inventory::iter::<__TenantTable>
        .into_iter()
        .filter_map(|table| {
            Some((
                table.table.to_ascii_lowercase(),
                table.column?.to_ascii_lowercase(),
            ))
        })
        .filter(|(table, _)| referenced.contains(table) || mentions(sql, dialect, table))
        .collect();
    if tenant_tables.is_empty() {
        return Ok(());
    }
    if has_multiple_statements(sql, dialect) {
        return refuse(
            &tenant_tables[0].0,
            "a call with several statements can't be checked",
        );
    }

    let verb = normalised.split(' ').next().unwrap_or_default();
    if verb == "select" {
        return Ok(());
    }
    let stripped = strip_comments(sql, dialect);
    let opaque = has_opaque_string(&stripped, dialect) || has_opaque_string(sql, dialect);
    if opaque {
        return refuse(
            &tenant_tables[0].0,
            "it has quoting or comments the guard can't read reliably on this database",
        );
    }
    let target = target_of(&stripped, dialect);
    if target.as_ref().is_some_and(|target| target.multi) {
        return refuse(
            &tenant_tables[0].0,
            "a write to several tables can't be checked",
        );
    }
    let Some((table, column)) = target.as_ref().and_then(|target| {
        tenant_tables
            .iter()
            .find(|(table, _)| *table == target.name)
    }) else {
        // A write whose target the guard can't read, or a statement that only reads tenant
        // tables while writing elsewhere (such as `insert into other select … from posts`). On
        // MySQL an update joined to other tables writes to all of them, so only the plain form
        // counts as writing elsewhere.
        let (table, _) = &tenant_tables[0];
        let writes_elsewhere = target.as_ref().is_some_and(|target| {
            !target.modified
                && (verb != "update" || dialect != Dialect::MySql || target.set_follows)
        });
        return match verb {
            "insert" | "update" | "delete" if writes_elsewhere => Ok(()),
            _ => refuse(
                table,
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
    let statement = Statement {
        normalised: &normalised,
        original: stripped.split_whitespace().collect::<Vec<_>>().join(" "),
        set_follows: target.set_follows,
        dialect,
        key,
        only_table: referenced.len() == 1,
        vouched: token.as_ref().map(|(table, kind)| (table.as_str(), *kind)),
    };
    check_write(verb, table, column, &statement)
}

/// A statement that writes to a tenant table, as the guard reads it.
struct Statement<'a> {
    /// Lower case, whitespace collapsed.
    normalised: &'a str,
    /// Original case, comments removed, whitespace collapsed, so that the key is compared
    /// exactly.
    original: String,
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
    let scoped = || {
        is_scoped(
            &statement.original,
            table,
            column,
            statement.key,
            statement.only_table,
            statement.dialect,
        )
    };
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
        "update" if has_row_assignment(statement.normalised, statement.dialect) => refuse(
            table,
            "row assignments such as `SET (a, b) = (…)` can't be checked",
        ),
        "update" if assigns_column(statement.normalised, column, statement.dialect) => {
            refuse(table, "it sets the tenant column")
        }
        "update" if scoped() => Ok(()),
        "update" => refuse(table, "a mass update must start from `for_tenant()`"),
        "delete" if vouched(WriteKind::Delete) || scoped() => Ok(()),
        "delete" => refuse(table, "a mass delete must start from `for_tenant()`"),
        "truncate" => refuse(table, "truncate removes every tenant's rows"),
        _ => refuse(
            table,
            "the guard can't recognise this write as tenant-checked",
        ),
    }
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
}

fn target_of(sql: &str, dialect: Dialect) -> Option<Target> {
    let tokens = tokens(sql, dialect);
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
    let (name, mut index) = table_at(&tokens, index)?;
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
    Some(Target {
        name,
        only,
        star,
        set_follows: word(index, "set"),
        modified,
        multi: tokens.get(index) == Some(&Token::Punct(',')),
    })
}

/// The part of a statement between `marker` and the next top-level keyword in `ends`.
fn clause<'a>(
    statement: &'a str,
    marker: &str,
    ends: &[&str],
    dialect: Dialect,
) -> Option<&'a str> {
    let lower = statement.to_ascii_lowercase();
    let start = top_level_find(&lower, marker, dialect)? + marker.len();
    let rest = &lower[start..];
    let end = ends
        .iter()
        .filter_map(|end| top_level_find(rest, end, dialect))
        .min()
        .unwrap_or(rest.len());
    Some(&statement[start..start + end])
}

/// The byte offset of the first `needle` in `haystack` outside parentheses and quoted tokens:
/// `'…'` and `"…"` everywhere, `` `…` `` on MySQL and SQLite, and `[…]` on SQLite. (Statements
/// with backslashes in MySQL strings never get here: they're refused as opaque.)
fn top_level_find(haystack: &str, needle: &str, dialect: Dialect) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let mut depth = 0_i32;
    let mut closing: Option<u8> = None;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(close) = closing {
            if byte == close {
                closing = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' => closing = Some(byte),
            b'`' if dialect != Dialect::Postgres => closing = Some(b'`'),
            b'[' if dialect == Dialect::Sqlite => closing = Some(b']'),
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {
                if depth == 0 && haystack[index..].starts_with(needle) {
                    return Some(index);
                }
            }
        }
        index += 1;
    }
    None
}

/// Split `clause` on a top-level `separator`.
fn top_level_split<'a>(clause: &'a str, separator: &str, dialect: Dialect) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let mut rest = clause;
    while let Some(index) = top_level_find(&rest.to_ascii_lowercase(), separator, dialect) {
        parts.push(&rest[..index]);
        rest = &rest[index + separator.len()..];
    }
    parts.push(rest);
    parts
}

/// Whether an update's `SET` clause assigns `column`.
fn assigns_column(normalised: &str, column: &str, dialect: Dialect) -> bool {
    let Some(set) = clause(
        normalised,
        " set ",
        &[" where ", " returning ", " from ", " order by ", " limit "],
        dialect,
    ) else {
        // No readable `SET`: assume the worst.
        return true;
    };
    top_level_split(set, ",", dialect).iter().any(|assignment| {
        let target = assignment.split('=').next().unwrap_or_default();
        // `:=` is MySQL's assignment operator.
        let target = target.trim().trim_end_matches(':').trim();
        bare_identifier(target) == column
    })
}

/// Whether an update's `SET` clause has a row assignment, as in `SET (a, b) = (…)`, whose
/// columns the guard doesn't read.
fn has_row_assignment(normalised: &str, dialect: Dialect) -> bool {
    clause(
        normalised,
        " set ",
        &[" where ", " returning ", " from ", " order by ", " limit "],
        dialect,
    )
    .is_none_or(|set| {
        top_level_split(set, ",", dialect)
            .iter()
            .any(|assignment| assignment.trim_start().starts_with('('))
    })
}

/// Whether a `WHERE` clause has, outside parentheses, an operator that can make a later
/// conjunct not a conjunct: `OR` and `XOR`, MySQL's `||` (an `OR` unless `PIPES_AS_CONCAT`), and
/// `BETWEEN`, whose `AND` isn't a conjunction (`x BETWEEN 0 AND t.c = 'k'`). Read from tokens, so
/// spacing such as `OR(true)` doesn't matter.
fn has_top_level_disjunction(filter: &str, dialect: Dialect) -> bool {
    let tokens = tokens(filter, dialect);
    let mut depth = 0_i32;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::Punct('(') => depth += 1,
            Token::Punct(')') => depth -= 1,
            _ if depth != 0 => {}
            Token::Word(word) if matches!(word.as_str(), "or" | "xor" | "between") => return true,
            Token::Punct('|')
                if dialect == Dialect::MySql
                    && tokens.get(index + 1) == Some(&Token::Punct('|')) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Whether the statement's `WHERE` clause has the current tenant's literal predicate as a
/// top-level conjunct and no top-level `OR`. `statement` has normalised whitespace but its
/// original case, so that the key is compared exactly. An unqualified column counts only when
/// the statement names no other table.
fn is_scoped(
    statement: &str,
    table: &str,
    column: &str,
    key: &str,
    only_table: bool,
    dialect: Dialect,
) -> bool {
    let Some(filter) = clause(
        statement,
        " where ",
        &[" returning ", " order by ", " limit "],
        dialect,
    ) else {
        return false;
    };
    if has_top_level_disjunction(filter, dialect) {
        return false;
    }
    let literal = format!("'{key}'");
    top_level_split(filter, " and ", dialect)
        .iter()
        .any(|conjunct| {
            let conjunct = conjunct.trim();
            let conjunct = conjunct
                .strip_prefix('(')
                .and_then(|inner| inner.strip_suffix(')'))
                .unwrap_or(conjunct);
            let Some((lhs, rhs)) = conjunct.split_once(" = ") else {
                return false;
            };
            let lhs = lhs.trim().to_ascii_lowercase();
            let qualified = lhs
                .split('.')
                .map(|part| part.trim_matches(|c| c == '"' || c == '`' || c == '[' || c == ']'))
                .collect::<Vec<_>>();
            let names_column =
                qualified == [table, column] || (only_table && qualified == [column]);
            names_column && rhs.trim() == literal
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PG: Dialect = Dialect::Postgres;
    const MY: Dialect = Dialect::MySql;
    const LITE: Dialect = Dialect::Sqlite;

    fn scoped_in(sql: &str, dialect: Dialect) -> bool {
        is_scoped(
            &sql.split_whitespace().collect::<Vec<_>>().join(" "),
            "posts",
            "tenant_id",
            "acme",
            true,
            dialect,
        )
    }

    fn scoped(sql: &str) -> bool {
        scoped_in(sql, PG)
    }

    fn normalise(sql: &str) -> String {
        crate::sql::normalise(sql, PG)
    }

    fn strip_comments(sql: &str) -> String {
        crate::sql::strip_comments(sql, PG)
    }

    fn target_of(sql: &str) -> Option<Target> {
        super::target_of(sql, PG)
    }

    fn assigns_column(sql: &str, column: &str) -> bool {
        super::assigns_column(sql, column, PG)
    }

    fn has_row_assignment(sql: &str) -> bool {
        super::has_row_assignment(sql, PG)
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
            &normalise("update posts set tenant_id = case when id = 1 then 'globex' end where x"),
            "tenant_id"
        ));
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
        assert!(assigns_column(
            &normalise("update posts set title = $1, tenant_id = $2 where x"),
            "tenant_id"
        ));
        assert!(!assigns_column(
            &normalise("update posts set title = $1 where tenant_id = $2"),
            "tenant_id"
        ));
        assert!(!assigns_column(
            &normalise("update posts set title = case when tenant_id = $1 then $2 end where x"),
            "tenant_id"
        ));
    }

    /// REVIEW-3 R3-3: `ONLY`, `table*`, row assignments and comments.
    #[test]
    fn reads_only_star_row_assignments_and_comments() {
        let target = |sql| target_of(sql).unwrap();
        assert!(target("UPDATE ONLY posts SET tenant_id = 'b' WHERE id = 1").only);
        assert!(target("DELETE FROM ONLY posts WHERE tenant_id = 'a'").only);
        assert!(target("delete from posts* where x").star);
        assert!(!target("delete from posts where x").only);
        assert!(has_row_assignment(&normalise(
            "UPDATE posts SET (title, tenant_id) = ('x', 'a') WHERE posts.tenant_id = 'b'"
        )));
        assert!(has_row_assignment(&normalise(
            "update posts set title = 'x', (slug, tenant_id) = ('y', 'a') where x"
        )));
        assert!(!has_row_assignment(&normalise(
            "update posts set title = coalesce($1, 'x') where x"
        )));
        // A predicate inside a comment isn't there once comments are stripped.
        let stripped =
            strip_comments("DELETE FROM posts WHERE true /* and posts.tenant_id = 'acme' and */");
        assert!(!scoped(&stripped));
        assert!(!scoped(&strip_comments(
            "DELETE FROM posts WHERE true -- and posts.tenant_id = 'acme'\n"
        )));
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
        let target = |sql, dialect| super::target_of(sql, dialect).unwrap();
        assert!(target("update low_priority ignore posts set a = 1", MY).modified);
        assert_eq!(target("update ignore posts set a = 1", MY).name, "posts");
        assert!(target("update or replace posts set a = 1", LITE).modified);
        assert!(target("update posts, comments set a = 1", MY).multi);
        assert!(target("delete from posts, comments using posts join comments", MY).multi);
        assert!(!target("delete from posts.* using posts", MY).multi);
        assert!(super::assigns_column(
            &crate::sql::normalise("update posts set tenant_id := 'x' where y", MY),
            "tenant_id",
            MY
        ));
        assert!(super::assigns_column(
            &crate::sql::normalise("update posts set `tenant_id` = 'x' where y", MY),
            "tenant_id",
            MY
        ));
        assert!(super::assigns_column(
            &crate::sql::normalise(
                "update posts set title = 'x', tenant_id = 'y' order by id limit 1",
                MY
            ),
            "tenant_id",
            MY
        ));
    }
}
