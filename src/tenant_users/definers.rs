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
//!
//! The lock goes when its connection is lost, and MySQL then lets in the rows that waited for it.
//! So before a trigger is dropped its table gets a [guard](GUARD): a trigger that refuses every
//! write the other would have seen, and holds that one's statement. It's dropped once the other is
//! there again; left behind, it's reported like a trigger with another definer, and [`recreate`]
//! makes the trigger from it.

use crate::TenantKey;

/// How a guard's name begins; the rest is a digest of its trigger's name.
#[cfg(feature = "mysql")]
const GUARD: &str = "tenancy_remaking_";

/// A stored object whose definer isn't the tenant's account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Foreign {
    /// `view`, `procedure`, `function`, `trigger` or `event`.
    pub(crate) kind: &'static str,
    pub(crate) name: String,
    /// As the server records it, `user@host`.
    pub(crate) definer: String,
    /// A trigger whose guard is on its table.
    pub(crate) guarded: Option<Guarded>,
}

/// A trigger that was being made again: its guard refuses writes to its table until it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Guarded {
    table: String,
    /// `INSERT`, `UPDATE` or `DELETE`.
    event: String,
    /// Its `CREATE` statement, when it isn't there.
    missing: Option<String>,
}

impl std::fmt::Display for Foreign {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (kind, name) = (self.kind, &self.name);
        match &self.guarded {
            Some(guarded) => write!(
                f,
                "{kind} `{name}` (it was being made again, and until it is, each {} on `{}` is \
                 refused)",
                guarded.event, guarded.table
            ),
            None => write!(f, "{kind} `{name}` (definer `{}`)", self.definer),
        }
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
        .filter(|object| object.guarded.is_some() || Some(&object.definer) != own.as_ref())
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
                guarded: None,
            });
        }
    }
    let guards = admin
        .0
        .query(
            "SELECT TRIGGER_NAME AS name, EVENT_OBJECT_TABLE AS tbl, EVENT_MANIPULATION AS event, \
             ACTION_STATEMENT AS body, DEFINER AS definer FROM information_schema.TRIGGERS \
             WHERE TRIGGER_SCHEMA = ? AND LEFT(TRIGGER_NAME, CHAR_LENGTH(?)) = ?",
        )
        .bind(database.to_owned())
        .bind(GUARD)
        .bind(GUARD)
        .select()
        .await?;
    for row in guards {
        // One that isn't the package's stays an object like any other.
        let guard = text(&row, "name")?;
        let Some((name, create)) = guarded(&text(&row, "body")?) else {
            continue;
        };
        if guard != guard_name(&name) {
            continue;
        }
        let mut guarded = Guarded {
            table: text(&row, "tbl")?,
            event: text(&row, "event")?,
            missing: None,
        };
        found.retain(|object| object.kind != "trigger" || object.name != guard);
        let trigger = found
            .iter_mut()
            .find(|object| object.kind == "trigger" && object.name == name);
        if let Some(trigger) = trigger {
            trigger.guarded = Some(guarded);
        } else {
            guarded.missing = Some(create);
            found.push(Foreign {
                kind: "trigger",
                name,
                definer: text(&row, "definer")?,
                guarded: Some(guarded),
            });
        }
    }
    Ok(found)
}

/// The name of the guard of the trigger `name`.
#[cfg(feature = "mysql")]
fn guard_name(name: &str) -> String {
    let digest = <sha2::Sha256 as sha2::Digest>::digest(name.as_bytes());
    format!("{GUARD}{}", hex(&digest[..12]))
}

/// The statement that makes the guard of the trigger `name`, which `create` makes, on `table`.
/// It's `BEFORE`, whatever the trigger is, so nothing is written. The trigger's text is in a string
/// of hexadecimal digits, which a backup keeps as it is.
#[cfg(feature = "mysql")]
fn guard(name: &str, event: &str, table: &str, create: &str) -> String {
    let held = hex(format!("{name}\0{create}").as_bytes());
    format!(
        "CREATE TRIGGER IF NOT EXISTS {} BEFORE {event} ON {} FOR EACH ROW BEGIN \
         DECLARE remade LONGTEXT DEFAULT '{held}'; \
         SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = \
         'A trigger of this table is missing: run tenants:db-users for the tenant'; END",
        quote(&guard_name(name)),
        quote(table)
    )
}

/// The trigger's name and `CREATE` statement in a guard's `body`.
#[cfg(feature = "mysql")]
fn guarded(body: &str) -> Option<(String, String)> {
    let (_, held) = body.split_once("DECLARE remade LONGTEXT DEFAULT '")?;
    let (held, _) = held.split_once('\'')?;
    if held.len() % 2 != 0 || !held.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = (0..held.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&held[at..at + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    let text = String::from_utf8(bytes).ok()?;
    let (name, create) = text.split_once('\0')?;
    Some((name.to_owned(), create.to_owned()))
}

/// `bytes` in hexadecimal digits.
#[cfg(feature = "mysql")]
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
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
        let ran = again(&tenant, object, table.as_ref(), create).await;
        if let Err(error) = ran {
            // A view is replaced in one statement; the others are dropped first.
            let missing = match (object.kind, table) {
                ("view", _) => String::new(),
                (_, Some((table, event))) => format!(
                    ". It may be MISSING now, and until it's made again each {event} on `{table}` \
                     is refused, so no row misses it: run `tenants:db-users --tenant={key}` again. \
                     The trigger `{}` refuses them, and goes once `{}` is there. It's made with: \
                     {create}",
                    guard_name(&object.name),
                    object.name
                ),
                _ => format!(
                    ". It was dropped first, so it may be MISSING now: look for it in `{database}`, \
                     and if it's gone run this there as the tenant's account: {create}"
                ),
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

/// `object`'s `CREATE` statement without its `DEFINER` clause, and for a trigger its table and
/// event.
#[cfg(feature = "mysql")]
async fn created(
    admin: &mut super::Admin,
    database: &str,
    object: &Foreign,
) -> laravel::Result<(Option<(String, String)>, String)> {
    if let Some(Guarded {
        table,
        event,
        missing: Some(create),
    }) = &object.guarded
    {
        return Ok((Some((table.clone(), event.clone())), create.clone()));
    }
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
                "SELECT EVENT_OBJECT_TABLE AS name, EVENT_MANIPULATION AS event \
                 FROM information_schema.TRIGGERS \
                 WHERE TRIGGER_SCHEMA = ? AND TRIGGER_NAME = ?",
            )
            .bind(database.to_owned())
            .bind(object.name.clone())
            .select_one()
            .await?
            .ok_or_else(|| laravel::Error::msg(format!("{object}'s table wasn't found")))?;
        Some((self::text(&rows, "name")?, self::text(&rows, "event")?))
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
    table: Option<&(String, String)>,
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
            let (table, event) =
                table.ok_or_else(|| laravel::Error::msg("a trigger without a table"))?;
            let guard = guard(&object.name, event, table, create);
            let table = quote(table);
            let locked = || async {
                // In a transaction for its connection only (these statements commit by
                // themselves): it stays on one, and nothing in it is sent again. Repeated on a
                // new session they'd run without the lock.
                let mut session = tenant.begin().await?;
                let mut made = Ok(());
                for sql in [
                    format!("LOCK TABLES {table} WRITE"),
                    // From here to its drop no row gets in without the trigger, lock or no lock.
                    guard.clone(),
                    format!("DROP TRIGGER IF EXISTS {name}"),
                    create.to_owned(),
                    format!(
                        "DROP TRIGGER IF EXISTS {}",
                        quote(&guard_name(&object.name))
                    ),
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

    #[cfg(feature = "mysql")]
    #[test]
    fn a_guard_holds_its_triggers_statement() {
        use super::{GUARD, guard, guard_name, guarded};

        let (name, create) = (
            "tid`y é",
            "CREATE TRIGGER `tid``y é` BEFORE INSERT ON `n` …'\\'",
        );
        let statement = guard(name, "INSERT", "n`", create);
        assert!(statement.contains(" BEFORE INSERT ON `n``` FOR EACH ROW"));
        assert_eq!(
            guarded(&statement),
            Some((name.to_owned(), create.to_owned()))
        );
        assert!(guard_name(name).starts_with(GUARD));
        assert!(guard_name(&"x".repeat(64)).len() <= 64);
        assert_eq!(guarded("BEGIN END"), None);
    }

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
