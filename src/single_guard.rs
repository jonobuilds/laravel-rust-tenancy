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
//! Single-database mode stays experimental until row-level security arrives in 0.2.

use crate::models::__TenantTable;
use crate::sql::{bare_identifier, normalise, referenced_tables};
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
pub(crate) fn check(sql: &str) -> laravel::Result<()> {
    let Some(key) = scope_key()? else {
        return Ok(());
    };
    let key = key.as_str();
    // Every statement takes the task's token, so a token authorises only the next statement.
    let token = tenancy::take_write_token();
    let normalised = normalise(sql);
    let referenced = referenced_tables(&normalised);
    let tenant_tables: Vec<(String, String)> = inventory::iter::<__TenantTable>
        .into_iter()
        .filter_map(|table| {
            Some((
                table.table.to_ascii_lowercase(),
                table.column?.to_ascii_lowercase(),
            ))
        })
        .filter(|(table, _)| referenced.contains(table))
        .collect();
    if tenant_tables.is_empty() {
        return Ok(());
    }

    let verb = normalised.split(' ').next().unwrap_or_default();
    if verb == "select" {
        return Ok(());
    }
    let target = target_table(&normalised);
    let Some((table, column)) = target
        .as_ref()
        .and_then(|target| tenant_tables.iter().find(|(table, _)| table == target))
    else {
        // A write whose target the guard can't read, or a statement that only reads tenant
        // tables while writing elsewhere (such as `insert into other select … from posts`).
        let (table, _) = &tenant_tables[0];
        return match verb {
            "insert" | "update" | "delete" if target.is_some() => Ok(()),
            _ => refuse(
                table,
                "the guard can't recognise this write as tenant-checked",
            ),
        };
    };

    let statement = Statement {
        normalised: &normalised,
        original: sql.split_whitespace().collect::<Vec<_>>().join(" "),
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
    /// Original case, whitespace collapsed, so that the key is compared exactly.
    original: String,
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
        )
    };
    match verb {
        "insert" if vouched(WriteKind::Insert) => Ok(()),
        "insert" => refuse(
            table,
            "only model creates are allowed; use `insert_for_tenant` or `upsert_for_tenant`",
        ),
        "update" if vouched(WriteKind::Update) => Ok(()),
        "update" if has_alias(statement.normalised, table) => {
            refuse(table, "updates through a table alias can't be checked")
        }
        "update" if assigns_column(statement.normalised, column) => {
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

/// The table an `insert into`, `update` or `delete from` writes to.
fn target_table(normalised: &str) -> Option<String> {
    let mut words = normalised.split(' ');
    let verb = words.next()?;
    let target = match verb {
        "insert" | "delete" => {
            let _into_or_from = words.next()?;
            words.next()?
        }
        "update" => {
            let next = words.next()?;
            if next == "only" { words.next()? } else { next }
        }
        _ => return None,
    };
    let target = target.split('(').next().unwrap_or(target);
    Some(bare_identifier(target))
}

/// Whether `update <table>` is followed by an alias rather than `set`.
fn has_alias(normalised: &str, table: &str) -> bool {
    let mut words = normalised.split(' ').skip(1);
    let mut next = words.next();
    if next == Some("only") {
        next = words.next();
    }
    if next.map(bare_identifier).as_deref() != Some(table) {
        return true;
    }
    words.next() != Some("set")
}

/// The part of a statement between `marker` and the next top-level keyword in `ends`.
fn clause<'a>(statement: &'a str, marker: &str, ends: &[&str]) -> Option<&'a str> {
    let lower = statement.to_ascii_lowercase();
    let start = top_level_find(&lower, marker)? + marker.len();
    let rest = &lower[start..];
    let end = ends
        .iter()
        .filter_map(|end| top_level_find(rest, end))
        .min()
        .unwrap_or(rest.len());
    Some(&statement[start..start + end])
}

/// The byte offset of the first `needle` in `haystack` outside parentheses and quoted strings.
fn top_level_find(haystack: &str, needle: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let (mut depth, mut in_string, mut in_identifier) = (0_i32, false, false);
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        match byte {
            b'\'' if !in_identifier => in_string = !in_string,
            b'"' if !in_string => in_identifier = !in_identifier,
            b'(' if !in_string && !in_identifier => depth += 1,
            b')' if !in_string && !in_identifier => depth -= 1,
            _ => {}
        }
        if depth == 0 && !in_string && !in_identifier && haystack[index..].starts_with(needle) {
            return Some(index);
        }
        index += 1;
    }
    None
}

/// Split `clause` on a top-level `separator`.
fn top_level_split<'a>(clause: &'a str, separator: &str) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let mut rest = clause;
    while let Some(index) = top_level_find(&rest.to_ascii_lowercase(), separator) {
        parts.push(&rest[..index]);
        rest = &rest[index + separator.len()..];
    }
    parts.push(rest);
    parts
}

/// Whether an update's `SET` clause assigns `column`.
fn assigns_column(normalised: &str, column: &str) -> bool {
    let Some(set) = clause(normalised, " set ", &[" where ", " returning ", " from "]) else {
        // No readable `SET`: assume the worst.
        return true;
    };
    top_level_split(set, ",").iter().any(|assignment| {
        let target = assignment.split('=').next().unwrap_or_default().trim();
        bare_identifier(target) == column
    })
}

/// Whether the statement's `WHERE` clause has the current tenant's literal predicate as a
/// top-level conjunct and no top-level `OR`. `statement` has normalised whitespace but its
/// original case, so that the key is compared exactly. An unqualified column counts only when
/// the statement names no other table.
fn is_scoped(statement: &str, table: &str, column: &str, key: &str, only_table: bool) -> bool {
    let Some(filter) = clause(
        statement,
        " where ",
        &[" returning ", " order by ", " limit "],
    ) else {
        return false;
    };
    if top_level_find(&filter.to_ascii_lowercase(), " or ").is_some() {
        return false;
    }
    let literal = format!("'{key}'");
    top_level_split(filter, " and ").iter().any(|conjunct| {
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
            .map(|part| part.trim_matches('"'))
            .collect::<Vec<_>>();
        let names_column = qualified == [table, column] || (only_table && qualified == [column]);
        names_column && rhs.trim() == literal
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scoped(sql: &str) -> bool {
        is_scoped(
            &sql.split_whitespace().collect::<Vec<_>>().join(" "),
            "posts",
            "tenant_id",
            "acme",
            true,
        )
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
            target_table(&normalise("update \"public\".\"posts\" set x = 1")).as_deref(),
            Some("posts")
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

    #[test]
    fn reads_targets_aliases_and_assignments() {
        assert_eq!(
            target_table(&normalise("insert into \"posts\" (\"a\") values ($1)")).as_deref(),
            Some("posts")
        );
        assert_eq!(
            target_table(&normalise("UPDATE public.posts SET x = 1")).as_deref(),
            Some("posts")
        );
        assert_eq!(
            target_table(&normalise("delete from \"posts\" where 1 = 1")).as_deref(),
            Some("posts")
        );
        assert!(has_alias(
            &normalise("update \"posts\" as \"p\" set \"title\" = $1"),
            "posts"
        ));
        assert!(has_alias(
            &normalise("update posts p set title = $1"),
            "posts"
        ));
        assert!(!has_alias(
            &normalise("update \"posts\" set \"title\" = $1"),
            "posts"
        ));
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
}
