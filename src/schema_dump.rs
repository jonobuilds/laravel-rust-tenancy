//! Tenant schema dumps: `tenants:schema-dump` writes one tenant's tables, without their rows, to a
//! file, and a new tenant's database loads it before the migrations made since.
//!
//! The file is SQL under a first line that says which driver it's for and which migrations it
//! holds. Loading it needs no client tool. Only `pg_dump` is run, to write a PostgreSQL one.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use laravel::console::{Console, clap, command};
use laravel::container::Inject;
use laravel::db::{AssertSqlSafe, Connection, Driver};
use serde::{Deserialize, Serialize};

#[cfg(feature = "postgres")]
use crate::config::with_config;
use crate::migrations::TenantMigrations;
use crate::{TenantKey, Tenants};

/// Where `tenants:schema-dump` writes without `--path`, under the application's base path.
const DEFAULT_PATH: &str = "database/schema/tenant-schema.sql";

/// How the first line starts; a JSON [`Header`] follows.
const MAGIC: &str = "-- laravel-rust-tenancy schema dump ";

/// The line between two statements that are sent on their own.
const NEXT: &str = "-- tenancy: next statement";

/// The package's own tables in a tenant database, which every database gets for itself.
const OWN_TABLES: [&str; 4] = [
    crate::provisioning::TABLE,
    crate::migrations::TABLE,
    "tenant_migration_lock",
    // PostgreSQL dumps a serial column's sequence on its own.
    "tenant_migrations_id_seq",
];

/// The record MySQL keeps of a load that hasn't finished, beside the migrations'.
pub(crate) const RECORD: &str = "tenant schema dump";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Header {
    format: u32,
    driver: String,
    migrations: Vec<String>,
}

fn failure(reason: impl std::fmt::Display) -> laravel::Error {
    laravel::Error::msg(format!("tenant schema dump: {reason}"))
}

/// A tenant schema dump, read and checked.
#[derive(Debug, Clone)]
pub(crate) struct SchemaDump {
    text: Cow<'static, str>,
}

impl SchemaDump {
    pub(crate) const fn new(text: Cow<'static, str>) -> Self {
        Self { text }
    }

    /// What it holds, and its statements.
    fn parts(&self) -> laravel::Result<(Header, &str)> {
        let (first, sql) = self.text.split_once('\n').unwrap_or((&self.text, ""));
        let header = first
            .strip_prefix(MAGIC)
            .ok_or_else(|| failure("it wasn't written by `tenants:schema-dump`"))?;
        let header: Header = serde_json::from_str(header.trim())
            .map_err(|error| failure(format!("its first line can't be read: {error}")))?;
        if header.format != 1 {
            return Err(failure(format!(
                "its format, {}, is from another version of the package: write it again",
                header.format
            )));
        }
        Ok((header, sql))
    }

    /// The migrations it holds.
    pub(crate) fn migrations(&self) -> laravel::Result<Vec<String>> {
        Ok(self.parts()?.0.migrations)
    }

    /// Load it into `connection`'s database, on which no tenant migration has run, and record the
    /// migrations it holds as batch 1. On PostgreSQL and SQLite all of it or nothing; MySQL commits
    /// each statement, so there the database is marked until it's done.
    ///
    /// On a session of its own: what the dump sets on it ends with it.
    pub(crate) async fn load(&self, connection: &Connection) -> laravel::Result<()> {
        let (header, sql) = self.parts()?;
        let driver = connection.driver();
        if header.driver != driver.to_string() {
            return Err(failure(format!(
                "it was written on {}, and this tenant is on {driver}",
                header.driver
            )));
        }
        let session = crate::session::dedicated(connection.configuration().clone())?;
        let loaded = if driver == Driver::MySql {
            load_mysql(&session, &header, sql).await
        } else {
            session
                .transaction(async |tx| {
                    // On PostgreSQL the dump empties the search path, so the table is found first.
                    let insert = if driver == Driver::Postgres {
                        let schema = tx
                            .query(
                                "SELECT quote_ident(n.nspname) FROM pg_catalog.pg_class c \
                                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                                 WHERE c.oid = to_regclass('tenant_migrations')",
                            )
                            .scalar::<String>()
                            .await?
                            .ok_or_else(|| failure("the migrations table is missing"))?;
                        format!(
                            "INSERT INTO {schema}.tenant_migrations (migration, batch) VALUES ($1, 1)"
                        )
                    } else {
                        "INSERT INTO tenant_migrations (migration, batch) VALUES (?, 1)".to_owned()
                    };
                    for statement in statements(sql) {
                        tx.query(AssertSqlSafe(statement.to_owned()))
                            .unprepared()
                            .await?;
                    }
                    for name in &header.migrations {
                        tx.query(AssertSqlSafe(insert.clone()))
                            .bind(name.clone())
                            .statement()
                            .await?;
                    }
                    Ok(())
                })
                .await
        };
        session.close().await;
        loaded.map_err(|error| error.context("the tenant schema dump couldn't be loaded"))
    }
}

/// A dump's statements, in order. On PostgreSQL it's one piece, sent together.
fn statements(sql: &str) -> impl Iterator<Item = &str> {
    sql.split(NEXT)
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
}

async fn load_mysql(session: &Connection, header: &Header, sql: &str) -> laravel::Result<()> {
    // As a migration's own record: a database half loaded is refused from then on.
    session
        .query("INSERT INTO tenant_migrations (migration, batch, status) VALUES (?, 1, 'running')")
        .bind(RECORD)
        .statement()
        .await?;
    session
        .query("SET SESSION foreign_key_checks = 0")
        .unprepared()
        .await?;
    for statement in statements(sql) {
        session
            .query(AssertSqlSafe(statement.to_owned()))
            .unprepared()
            .await?;
    }
    session
        .transaction(async |tx| {
            tx.query("DELETE FROM tenant_migrations WHERE migration = ?")
                .bind(RECORD)
                .statement()
                .await?;
            for name in &header.migrations {
                tx.query("INSERT INTO tenant_migrations (migration, batch) VALUES (?, 1)")
                    .bind(name.clone())
                    .statement()
                    .await?;
            }
            Ok(())
        })
        .await
}

/// Write one tenant's schema, without any rows, for new tenants to start from.
///
/// The file holds the tables, and the names of the migrations that made them. Give it to
/// [`TenantMigrations::with_schema_dump`], and a new tenant's database loads it and then runs only
/// the migrations it doesn't hold. Rows that migrations inserted aren't in it: put those in a tenant
/// seeder. On PostgreSQL it needs `pg_dump` (see [`BackupTools`](crate::backup::BackupTools)); loading
/// it needs no tool on any driver. What migrations granted or revoked isn't in it either.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:schema-dump")]
pub struct DumpTenantSchema {
    /// The tenant whose schema to write. Every registered migration must have run on it.
    #[arg(long, value_name = "KEY")]
    tenant: String,
    /// Where to write it, under the application's base path unless absolute.
    #[arg(long, value_name = "PATH", default_value = DEFAULT_PATH)]
    path: PathBuf,
}

#[command]
impl DumpTenantSchema {
    async fn handle(
        self,
        tenants: Inject<Tenants>,
        migrations: Inject<TenantMigrations>,
        console: &mut Console,
    ) -> laravel::Result<u8> {
        crate::provisioning::require_database_mode("tenants:schema-dump")?;
        let key = TenantKey::parse(&self.tenant)?;
        let Some(tenant) = tenants.find(&key).await? else {
            console.error(format!("{key}: no such tenant"));
            return Ok(1);
        };
        if tenant.placement().is_schema() {
            console.error(format!(
                "{key} has a schema, not a database of its own: write the dump from a tenant that has one."
            ));
            return Ok(1);
        }
        let written = Arc::new(Mutex::new(String::new()));
        let text = Arc::clone(&written);
        let migrations = (*migrations).clone();
        let for_key = key.clone();
        crate::provisioning::with_tenant_database(
            &tenant,
            "tenants:schema-dump",
            move |connection| {
                Box::pin(async move {
                    let dumped = Box::pin(write(&connection, &migrations, &for_key)).await?;
                    *text.lock().unwrap_or_else(PoisonError::into_inner) = dumped;
                    Ok(())
                })
            },
        )
        .await?;
        let path = laravel::config().app.base_path.join(&self.path);
        let text = std::mem::take(&mut *written.lock().unwrap_or_else(PoisonError::into_inner));
        put(&path, &text)
            .map_err(|error| failure(format!("couldn't write `{}`: {error}", path.display())))?;
        console.success(format!(
            "{key}: schema written to `{}`. Add it to your `TenantMigrations` with \
             `.with_schema_dump(include_str!(..))`.",
            self.path.display()
        ));
        Ok(0)
    }
}

fn put(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)?;
    }
    std::fs::write(path, text)
}

/// The dump of the schema `connection`, tenant `key`'s, reaches.
async fn write(
    connection: &Connection,
    migrations: &TenantMigrations,
    key: &TenantKey,
) -> laravel::Result<String> {
    let statuses = migrations.status(connection).await?;
    if let Some(missing) = statuses.iter().find(|status| status.batch.is_none()) {
        return Err(failure(format!(
            "tenant `{key}` doesn't have the migration `{}`: run `tenants:migrate \
             --tenant={key}` first",
            missing.name
        )));
    }
    let mut names = migrations.unknown(connection).await?;
    names.extend(statuses.iter().map(|status| status.name.to_owned()));
    let driver = connection.driver();
    let header = Header {
        format: 1,
        driver: driver.to_string(),
        migrations: names.into_iter().collect(),
    };
    let sql = match driver {
        #[cfg(feature = "postgres")]
        Driver::Postgres => postgres(key).await?,
        #[cfg(feature = "mysql")]
        Driver::MySql => mysql(connection).await?.join(&format!("\n{NEXT}\n")),
        _ => sqlite(connection).await?.join(&format!("\n{NEXT}\n")),
    };
    Ok(format!(
        "{MAGIC}{}\n{}\n",
        serde_json::to_string(&header)?,
        sql.trim()
    ))
}

#[cfg(feature = "postgres")]
async fn postgres(key: &TenantKey) -> laravel::Result<String> {
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, key)?;
    let sql = crate::backup::postgres_schema(&config, &database, &OWN_TABLES).await?;
    let mut sql = without_psql_commands(&sql);
    // `pg_dump` leaves materialized views empty until they're refreshed, which one the migrations
    // made isn't. Oldest first, since a view may read an older one.
    let refresh = crate::connections::pending_connection(&database)?;
    let filled = refresh
        .query(
            "SELECT 'REFRESH MATERIALIZED VIEW ' || quote_ident(n.nspname) || '.' || \
             quote_ident(c.relname) || ';' FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind = 'm' AND c.relispopulated AND NOT EXISTS (SELECT 1 \
             FROM pg_catalog.pg_depend e WHERE e.classid = 'pg_catalog.pg_class'::regclass \
             AND e.objid = c.oid AND e.deptype = 'e') ORDER BY c.oid",
        )
        .select()
        .await;
    refresh.close().await;
    let filled = filled?;
    if !filled.is_empty() {
        // The dump emptied the search path, which a function that a view calls may need.
        sql.push_str("\nRESET search_path;");
    }
    for row in &filled {
        sql.push('\n');
        sql.push_str(&row.try_get::<String>(0)?);
    }
    Ok(sql)
}

/// `sql` without `\restrict` and `\unrestrict`, which are `psql`'s own. Any other line that starts
/// with a backslash is inside a literal.
#[cfg(feature = "postgres")]
fn without_psql_commands(sql: &str) -> String {
    sql.split('\n')
        .filter(|line| !line.starts_with("\\restrict ") && !line.starts_with("\\unrestrict "))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn sqlite(connection: &Connection) -> laravel::Result<Vec<String>> {
    let rows = connection
        .query(
            "SELECT name, tbl_name, sql FROM sqlite_master WHERE sql IS NOT NULL \
             AND tbl_name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND tbl_name NOT IN \
             (SELECT name FROM pragma_table_list WHERE schema = 'main' AND type = 'shadow') \
             ORDER BY rowid",
        )
        .select()
        .await?;
    let mut statements = Vec::new();
    for row in &rows {
        if !OWN_TABLES.contains(&row.try_get::<String>("tbl_name")?.as_str()) {
            // A trailing comment would hide what follows on its line.
            statements.push(format!("{}\n;", row.try_get::<String>("sql")?));
        }
    }
    Ok(statements)
}

/// Every table, then what may use them: `SHOW CREATE` for each, with no definer, so whoever loads
/// it becomes it.
#[cfg(feature = "mysql")]
async fn mysql(connection: &Connection) -> laravel::Result<Vec<String>> {
    // `SHOW CREATE TRIGGER` can't be prepared and kept, which this session never does.
    let session = crate::session::dedicated(connection.configuration().clone())?;
    let written = mysql_objects(connection, &session).await;
    session.close().await;
    written
}

#[cfg(feature = "mysql")]
async fn mysql_objects(
    connection: &Connection,
    session: &Connection,
) -> laravel::Result<Vec<String>> {
    let names = async |sql: &'static str| -> laravel::Result<Vec<String>> {
        let rows = connection.query(sql).select().await?;
        rows.iter().map(|row| row.try_get::<String>(0)).collect()
    };
    let show = async |what: &str, name: &str, column: usize| -> laravel::Result<(String, String)> {
        let sql = format!("SHOW CREATE {what} `{}`", name.replace('`', "``"));
        let rows = session.query(AssertSqlSafe(sql)).select().await?;
        let row = rows
            .first()
            .ok_or_else(|| failure(format!("the {what} `{name}` is gone")))?;
        let created = row.try_get::<Option<String>>(column)?.ok_or_else(|| {
            failure(format!(
                "the account isn't allowed to read the {what} `{name}`"
            ))
        })?;
        Ok((row.try_get::<String>(1)?, without_definer(&created)))
    };

    let mut statements = Vec::new();
    for table in names(
        "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() \
         AND TABLE_TYPE = 'BASE TABLE' ORDER BY TABLE_NAME",
    )
    .await?
    {
        if !OWN_TABLES.contains(&table.as_str()) {
            let (_, created) = show("TABLE", &table, 1).await?;
            statements.push(without_counter(&created));
        }
    }
    for (kind, sql) in [
        (
            "FUNCTION",
            "SELECT ROUTINE_NAME FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = DATABASE() \
             AND ROUTINE_TYPE = 'FUNCTION' ORDER BY ROUTINE_NAME",
        ),
        (
            "PROCEDURE",
            "SELECT ROUTINE_NAME FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = DATABASE() \
             AND ROUTINE_TYPE = 'PROCEDURE' ORDER BY ROUTINE_NAME",
        ),
    ] {
        for name in names(sql).await? {
            let (mode, created) = show(kind, &name, 2).await?;
            statements.push(set_mode(&mode));
            statements.push(created);
        }
    }
    for view in views_in_order(connection).await? {
        statements.push(show("VIEW", &view, 1).await?.1);
    }
    // Not from `ACTION_STATEMENT`, which has lost the escapes in the trigger's literals.
    for name in names(
        "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE() \
         ORDER BY EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, ACTION_ORDER",
    )
    .await?
    {
        let (mode, created) = show("TRIGGER", &name, 2).await?;
        statements.push(set_mode(&mode));
        statements.push(without_order(&created));
    }
    for name in names(
        "SELECT EVENT_NAME FROM information_schema.EVENTS WHERE EVENT_SCHEMA = DATABASE() \
         ORDER BY EVENT_NAME",
    )
    .await?
    {
        let (mode, created) = show("EVENT", &name, 3).await?;
        statements.push(set_mode(&mode));
        statements.push(created);
    }
    Ok(statements)
}

/// The database's views, each after those it reads.
#[cfg(feature = "mysql")]
async fn views_in_order(connection: &Connection) -> laravel::Result<Vec<String>> {
    let rows = connection
        .query(
            "SELECT v.TABLE_NAME, u.TABLE_NAME FROM information_schema.VIEWS v \
             LEFT JOIN information_schema.VIEW_TABLE_USAGE u ON u.VIEW_SCHEMA = v.TABLE_SCHEMA \
             AND u.VIEW_NAME = v.TABLE_NAME AND u.TABLE_SCHEMA = v.TABLE_SCHEMA \
             WHERE v.TABLE_SCHEMA = DATABASE() ORDER BY v.TABLE_NAME",
        )
        .select()
        .await?;
    let mut reads: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for row in &rows {
        let used = reads.entry(row.try_get::<String>(0)?).or_default();
        used.extend(row.try_get::<Option<String>>(1)?);
    }
    let mut ordered = Vec::new();
    while !reads.is_empty() {
        let next: Vec<String> = reads
            .iter()
            .filter(|(_, used)| !used.iter().any(|name| reads.contains_key(name)))
            .map(|(name, _)| name.clone())
            .collect();
        if next.is_empty() {
            return Err(failure("the views read each other in a circle"));
        }
        for name in next {
            reads.remove(&name);
            ordered.push(name);
        }
    }
    Ok(ordered)
}

#[cfg(feature = "mysql")]
fn set_mode(mode: &str) -> String {
    format!("SET SESSION sql_mode = '{}'", mode.replace('\'', "''"))
}

/// `created` without the first ``DEFINER=`user`@`host` `` that `SHOW CREATE` writes before the
/// object's kind.
#[cfg(feature = "mysql")]
fn without_definer(created: &str) -> String {
    // In double quotes for what was made under `ANSI_QUOTES`.
    let Some(at) = created
        .find("DEFINER=")
        .filter(|at| created[at + "DEFINER=".len()..].starts_with(['`', '"']))
    else {
        return created.to_owned();
    };
    // Only in the statement's own head, never in a body.
    if created[..at]
        .split_whitespace()
        .any(|word| !matches!(word, "CREATE") && !word.starts_with("ALGORITHM="))
    {
        return created.to_owned();
    }
    let rest = &created[at + "DEFINER=".len()..];
    let Some(end) = quoted_end(rest)
        .filter(|end| rest[*end..].starts_with('@'))
        .and_then(|end| Some(end + 1 + quoted_end(&rest[end + 1..])?))
    else {
        return created.to_owned();
    };
    format!("{}{}", &created[..at], rest[end..].trim_start())
}

/// A `CREATE TRIGGER` without `FOLLOWS other` or `PRECEDES other`: the other may not be there yet, and
/// the triggers are made in their order anyway.
#[cfg(feature = "mysql")]
fn without_order(created: &str) -> String {
    // The header's, since a body comes after it.
    let lower = created.to_ascii_lowercase();
    let after_space = |at: usize| at + (lower[at..].len() - lower[at..].trim_start().len());
    let clause = lower.match_indices("each").find_map(|(each, word)| {
        let row = after_space(each + word.len());
        lower[row..]
            .starts_with("row")
            .then(|| after_space(row + "row".len()))
    });
    let Some(at) = clause else {
        return created.to_owned();
    };
    let Some(word) = ["follows", "precedes"]
        .into_iter()
        .find(|word| lower[at..].starts_with(word))
    else {
        return created.to_owned();
    };
    let other = after_space(at + word.len());
    let end = quoted_end(&created[other..])
        .or_else(|| created[other..].find(char::is_whitespace))
        .map_or(created.len(), |end| other + end);
    format!("{}{}", &created[..at], created[end..].trim_start())
}

/// Where the name in backquotes or double quotes that `text` starts with ends.
#[cfg(feature = "mysql")]
fn quoted_end(text: &str) -> Option<usize> {
    let quote = text.chars().next().filter(|c| matches!(c, '`' | '"'))?;
    let mut rest = &text[1..];
    let mut end = 1;
    loop {
        let at = rest.find(quote)?;
        end += at + 1;
        rest = &rest[at + 1..];
        match rest.strip_prefix(quote) {
            Some(more) => {
                rest = more;
                end += 1;
            }
            None => return Some(end),
        }
    }
}

/// A `SHOW CREATE TABLE` without the next `AUTO_INCREMENT` value, which is the tenant's own. It's
/// among the options after the last line's closing bracket.
#[cfg(feature = "mysql")]
fn without_counter(created: &str) -> String {
    let Some(tail) = created.rfind("\n)") else {
        return created.to_owned();
    };
    let Some(at) = created[tail..].find(" AUTO_INCREMENT=") else {
        return created.to_owned();
    };
    let at = tail + at;
    let digits = at + " AUTO_INCREMENT=".len();
    let end = created[digits..]
        .find(|c: char| !c.is_ascii_digit())
        .map_or(created.len(), |end| digits + end);
    format!("{}{}", &created[..at], &created[end..])
}

#[cfg(all(test, feature = "mysql"))]
mod tests {
    use super::*;

    #[test]
    fn a_definer_goes_and_a_body_stays() {
        assert_eq!(
            without_definer("CREATE DEFINER=`a``b`@`%` PROCEDURE `p`() SELECT 'DEFINER=`x`@`y` '"),
            "CREATE PROCEDURE `p`() SELECT 'DEFINER=`x`@`y` '"
        );
        assert_eq!(
            without_definer(
                "CREATE ALGORITHM=UNDEFINED DEFINER=`a`@`h` SQL SECURITY DEFINER VIEW `v` AS select 1"
            ),
            "CREATE ALGORITHM=UNDEFINED SQL SECURITY DEFINER VIEW `v` AS select 1"
        );
        let body = "CREATE TABLE `t` (\n  `a` int COMMENT 'DEFINER=`x`@`y`'\n)";
        assert_eq!(without_definer(body), body);
    }

    #[test]
    fn a_tables_counter_goes_and_its_comments_stay() {
        assert_eq!(
            without_counter(
                "CREATE TABLE `t` (\n  `a` int COMMENT ' AUTO_INCREMENT=7'\n) ENGINE=InnoDB AUTO_INCREMENT=42 DEFAULT CHARSET=utf8mb4"
            ),
            "CREATE TABLE `t` (\n  `a` int COMMENT ' AUTO_INCREMENT=7'\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"
        );
    }
}
