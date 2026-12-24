//! Views, routines, triggers and events in a MySQL tenant's database whose `DEFINER` isn't the
//! tenant's own account (R8-1).
//!
//! A stored object runs with its definer's rights (`SQL SECURITY DEFINER`, the default). Tenant
//! migrations run as the tenant's own account once it has one, so what they make has that
//! account as its definer. A tenant migrated before it had one (an adopted tenant: provisioned
//! before `tenant_database_users` was on, given its account by `tenants:db-users` later) has
//! objects whose definer is the admin account, which can read every tenant database on the
//! server. The tenant's account holds `ALL` on its own database, so it could put a function of
//! its own under such an object and run it with the admin account's rights.
//!
//! [`recreate`] makes each such object again as the tenant's own account, so its definer is
//! that account: the body read as the admin account (which may read it), the object dropped
//! and created again on a connection logged in as the tenant. A trigger is dropped and made
//! again with its table locked, so no row is written meanwhile without it.

use crate::TenantKey;

/// A stored object whose definer isn't the tenant's account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Foreign {
    /// `view`, `procedure`, `function`, `trigger` or `event`.
    pub(crate) kind: &'static str,
    pub(crate) name: String,
    /// As the server records it, `user@host`.
    pub(crate) definer: String,
}

impl std::fmt::Display for Foreign {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} `{}` (definer `{}`)",
            self.kind, self.name, self.definer
        )
    }
}

/// The objects in `database` whose definer isn't tenant `key`'s stored account, on the server in
/// scope: all of them when the tenant has no account yet.
#[cfg(feature = "mysql")]
pub(crate) async fn foreign(key: &TenantKey, database: &str) -> laravel::Result<Vec<Foreign>> {
    let own = match super::credentials(key).await? {
        Some(credentials) => {
            let host = crate::config::with_config(|config| config.mysql_tenant_user_host.clone())?;
            Some(format!("{}@{host}", credentials.username))
        }
        None => None,
    };
    let mut admin = super::Admin::open().await?;
    let found = listed(&mut admin, database).await;
    admin.close().await;
    Ok(found?
        .into_iter()
        .filter(|object| Some(&object.definer) != own.as_ref())
        .collect())
}

/// Every view, routine, trigger and event in `database`, with its definer.
#[cfg(feature = "mysql")]
async fn listed(admin: &mut super::Admin, database: &str) -> laravel::Result<Vec<Foreign>> {
    crate::database::check_database_name(database, laravel::db::Driver::MySql)?;
    let queries = [
        "SELECT 'view' AS kind, TABLE_NAME AS name, DEFINER AS definer \
         FROM information_schema.VIEWS WHERE TABLE_SCHEMA = ?",
        "SELECT LOWER(ROUTINE_TYPE) AS kind, ROUTINE_NAME AS name, DEFINER AS definer \
         FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ?",
        "SELECT 'trigger' AS kind, TRIGGER_NAME AS name, DEFINER AS definer \
         FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = ?",
        "SELECT 'event' AS kind, EVENT_NAME AS name, DEFINER AS definer \
         FROM information_schema.EVENTS WHERE EVENT_SCHEMA = ?",
    ];
    let mut found = Vec::new();
    for sql in queries {
        let rows = admin
            .0
            .query(sql)
            .bind(database.to_owned())
            .select()
            .await?;
        for row in rows {
            let kind: String = text(&row, "kind")?;
            let kind = match kind.as_str() {
                "view" => "view",
                "procedure" => "procedure",
                "function" => "function",
                "trigger" => "trigger",
                "event" => "event",
                _ => continue,
            };
            found.push(Foreign {
                kind,
                name: text(&row, "name")?,
                definer: text(&row, "definer")?,
            });
        }
    }
    Ok(found)
}

/// A text column, which `information_schema` may return as binary.
#[cfg(feature = "mysql")]
fn text(row: &laravel::db::Row, column: &str) -> laravel::Result<String> {
    if let Ok(text) = row.try_get::<String>(column) {
        return Ok(text);
    }
    let bytes: Vec<u8> = row.try_get(column)?;
    String::from_utf8(bytes).map_err(|_| laravel::Error::msg(format!("`{column}` isn't UTF-8")))
}

/// Make each object in `database` whose definer isn't tenant `key`'s account again as that
/// account. Returns what was made again. Under the tenant's lock, held by the caller.
#[cfg(feature = "mysql")]
pub(crate) async fn recreate(key: &TenantKey, database: &str) -> laravel::Result<Vec<Foreign>> {
    let objects = foreign(key, database).await?;
    if objects.is_empty() {
        return Ok(objects);
    }
    let credentials = super::require(key).await?;
    // Each object's text, read as the admin account before anything is dropped: a routine's
    // body only its definer (here, typically the admin account) may read.
    let mut admin = super::Admin::open().await?;
    let mut statements = Vec::new();
    let read = async {
        for object in &objects {
            statements.push(created(&mut admin, database, object).await?);
        }
        Ok::<_, laravel::Error>(())
    }
    .await;
    admin.close().await;
    read?;

    let config = crate::connections::mysql_login_config(database, &credentials)?;
    let tenant = crate::session::dedicated(config)?;
    // The pool connects on first use: log in now, so a refusal is reported as one.
    if let Err(error) = tenant.query("SELECT 1").select_one().await {
        tenant.close().await;
        return Err({
            let error = crate::session::message(&error);
            super::refusal(&format!(
                "tenant `{key}`'s account couldn't log in to re-create its objects: {error}"
            ))
        });
    }
    let mut done = Vec::new();
    let mut result = Ok(());
    for (object, (table, create)) in objects.iter().zip(&statements) {
        let ran = again(&tenant, object, table.as_deref(), create).await;
        if let Err(error) = ran {
            // A view is replaced in one statement; the others are dropped first.
            let missing = if object.kind == "view" {
                String::new()
            } else {
                format!(
                    ". It was dropped first, so it may be MISSING now: look for it in `{database}`, \
                     and if it's gone run this there as the tenant's account: {create}"
                )
            };
            result = Err(super::refusal(&format!(
                "tenant `{key}`'s {object} couldn't be made again with its own account as \
                 definer ({error}); {} were{missing}",
                done.len()
            )));
            break;
        }
        done.push(object.clone());
    }
    tenant.close().await;
    result.map(|()| done)
}

/// `object`'s `CREATE` statement without its `DEFINER` clause, and for a trigger its table.
#[cfg(feature = "mysql")]
async fn created(
    admin: &mut super::Admin,
    database: &str,
    object: &Foreign,
) -> laravel::Result<(Option<String>, String)> {
    let name = quote(&object.name);
    let (show, column) = match object.kind {
        "view" => ("VIEW", "Create View"),
        "procedure" => ("PROCEDURE", "Create Procedure"),
        "function" => ("FUNCTION", "Create Function"),
        "trigger" => ("TRIGGER", "SQL Original Statement"),
        _ => ("EVENT", "Create Event"),
    };
    let row = admin
        .0
        .query(laravel::db::AssertSqlSafe(format!(
            "SHOW CREATE {show} `{database}`.{name}"
        )))
        .select_one()
        .await?
        .ok_or_else(|| laravel::Error::msg(format!("{object} wasn't found")))?;
    let text = text(&row, column).map_err(|_| {
        super::refusal(&format!(
            "the admin account can't read {object}'s definition, so it wasn't made again"
        ))
    })?;
    let statement = without_definer(&text)
        .ok_or_else(|| laravel::Error::msg(format!("{object}'s definition has no definer")))?;
    let statement = if object.kind == "view" {
        statement.replacen("CREATE ", "CREATE OR REPLACE ", 1)
    } else {
        statement
    };
    let table = if object.kind == "trigger" {
        let rows = admin
            .0
            .query(
                "SELECT EVENT_OBJECT_TABLE AS name FROM information_schema.TRIGGERS \
                 WHERE TRIGGER_SCHEMA = ? AND TRIGGER_NAME = ?",
            )
            .bind(database.to_owned())
            .bind(object.name.clone())
            .select_one()
            .await?
            .ok_or_else(|| laravel::Error::msg(format!("{object}'s table wasn't found")))?;
        Some(self::text(&rows, "name")?)
    } else {
        None
    };
    Ok((table, statement))
}

/// Drop `object` and run `create`, as the tenant's account: a view replaced in one statement, a
/// trigger with its table locked.
#[cfg(feature = "mysql")]
async fn again(
    tenant: &laravel::db::Connection,
    object: &Foreign,
    table: Option<&str>,
    create: &str,
) -> laravel::Result<()> {
    // As text, on the tenant session's one connection: `LOCK TABLES` holds for the session.
    let run = |sql: String| async move {
        tenant
            .query(laravel::db::AssertSqlSafe(sql))
            .unprepared()
            .await
            .map(drop)
    };
    let name = quote(&object.name);
    // `IF EXISTS`: a `DROP` whose reply was lost is sent again, and a second plain one would fail
    // before the object is made again.
    match object.kind {
        "view" => run(create.to_owned()).await?,
        "trigger" => {
            let table = quote(table.unwrap_or_default());
            let locked = || async {
                // In a transaction for its connection only (these statements commit by
                // themselves): it stays on one, and nothing in it is sent again. Repeated on a
                // new session they'd run without the lock, and a row written in between would
                // miss the trigger.
                let mut session = tenant.begin().await?;
                let mut made = Ok(());
                for sql in [
                    format!("LOCK TABLES {table} WRITE"),
                    format!("DROP TRIGGER IF EXISTS {name}"),
                    create.to_owned(),
                ] {
                    let ran = session.query(laravel::db::AssertSqlSafe(sql)).unprepared();
                    made = ran.await.map(drop);
                    if made.is_err() {
                        break;
                    }
                }
                let unlocked = session.query("UNLOCK TABLES").unprepared().await.map(drop);
                made?;
                unlocked?;
                session.commit().await
            };
            match locked().await {
                // The lock went with the connection: all of it again.
                Err(error) if laravel::db::is_lost_connection(&error) => locked().await?,
                made => made?,
            }
        }
        kind => {
            let drop = kind.to_ascii_uppercase();
            run(format!("DROP {drop} IF EXISTS {name}")).await?;
            run(create.to_owned()).await?;
        }
    }
    Ok(())
}

/// A name in backticks.
#[cfg(feature = "mysql")]
fn quote(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// `statement` with its first `DEFINER=user@host` clause removed, or `None` without one. The
/// clause is in the statement's head, before any body, so the first one is it.
#[cfg(any(feature = "mysql", test))]
pub(crate) fn without_definer(statement: &str) -> Option<String> {
    let (start, end) = definer_clause(statement)?;
    let mut out = String::with_capacity(statement.len());
    out.push_str(&statement[..start]);
    out.push_str(statement[end..].trim_start());
    Some(out)
}

/// The byte range of the first `DEFINER=…@… ` clause in `text`, and the definer it names.
#[cfg(any(feature = "mysql", test))]
fn definer_clause(text: &str) -> Option<(usize, usize)> {
    let start = text.find("DEFINER=")?;
    let (_, end) = parse_definer(&text[start + "DEFINER=".len()..])?;
    Some((start, start + "DEFINER=".len() + end))
}

/// The definer at the start of `text` (after `DEFINER=`): `user@host`, each part quoted with
/// backticks or single quotes, or bare; and how many bytes it took.
pub(crate) fn parse_definer(text: &str) -> Option<(String, usize)> {
    let (account, taken) = part(text)?;
    let rest = text[taken..].strip_prefix('@')?;
    let (host, more) = part(rest)?;
    Some((format!("{account}@{host}"), taken + 1 + more))
}

/// One quoted or bare part of an account name.
fn part(text: &str) -> Option<(String, usize)> {
    let mut chars = text.char_indices();
    let (_, first) = chars.next()?;
    if first == '`' || first == '\'' {
        let mut value = String::new();
        let mut iter = text[1..].char_indices().peekable();
        while let Some((index, c)) = iter.next() {
            if c == first {
                if iter.peek().map(|&(_, next)| next) == Some(first) {
                    value.push(first);
                    iter.next();
                    continue;
                }
                return Some((value, 1 + index + 1));
            }
            value.push(c);
        }
        None
    } else {
        let end = text
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '%' | '.' | '-')))
            .unwrap_or(text.len());
        (end > 0).then(|| (text[..end].to_owned(), end))
    }
}

/// Without the `mysql` feature there's no MySQL tenant.
#[cfg(not(feature = "mysql"))]
#[allow(clippy::unused_async, reason = "the MySQL build's signature")]
pub(crate) async fn foreign(_key: &TenantKey, _database: &str) -> laravel::Result<Vec<Foreign>> {
    Ok(Vec::new())
}

/// Without the `mysql` feature there's no MySQL tenant.
#[cfg(not(feature = "mysql"))]
#[allow(clippy::unused_async, reason = "the MySQL build's signature")]
pub(crate) async fn recreate(_key: &TenantKey, _database: &str) -> laravel::Result<Vec<Foreign>> {
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::{parse_definer, without_definer};

    #[test]
    fn definers_are_read_in_every_quoting() {
        assert_eq!(
            parse_definer("`a``b`@`%` SQL"),
            Some(("a`b@%".to_owned(), 10))
        );
        assert_eq!(
            parse_definer("'u'@'localhost'*/"),
            Some(("u@localhost".to_owned(), 15))
        );
        assert_eq!(
            parse_definer("root@localhost "),
            Some(("root@localhost".to_owned(), 14))
        );
        assert_eq!(parse_definer("`unterminated@`%`"), None);
    }

    #[test]
    fn the_definer_clause_is_removed_from_the_head_only() {
        assert_eq!(
            without_definer(
                "CREATE ALGORITHM=UNDEFINED DEFINER=`admin`@`%` SQL SECURITY DEFINER VIEW `v` AS select 'DEFINER=`x`@`y`'"
            )
            .as_deref(),
            Some("CREATE ALGORITHM=UNDEFINED SQL SECURITY DEFINER VIEW `v` AS select 'DEFINER=`x`@`y`'")
        );
        assert_eq!(
            without_definer("CREATE DEFINER=`admin`@`%` PROCEDURE `p`() BEGIN END").as_deref(),
            Some("CREATE PROCEDURE `p`() BEGIN END")
        );
        assert_eq!(without_definer("CREATE VIEW v AS SELECT 1"), None);
    }
}
