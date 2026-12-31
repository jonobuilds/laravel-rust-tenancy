//! The central-connection rule for database-per-tenant mode. See [`CentralTableRule`].

use std::collections::HashSet;

use crate::models::registered_tenant_tables;
use crate::sql::{Dialect, has_unreadable, mentions};
use crate::{CentralTableRule, TenancyConfig, TenancyError, tenancy};

/// What the rule needs, fixed when the application boots.
pub(crate) struct CentralGuard {
    central: String,
    rule: CentralTableRule,
    tenant_tables: HashSet<String>,
    shared_tables: HashSet<String>,
}

impl CentralGuard {
    /// The guard for `config`, whose central connection is `central`.
    pub(crate) fn new(config: &TenancyConfig, central: String) -> Self {
        let mut tenant_tables: HashSet<String> = registered_tenant_tables().collect();
        tenant_tables.extend(
            config
                .tenant_tables
                .iter()
                .map(|table| table.to_ascii_lowercase()),
        );
        Self {
            central,
            rule: config.central_table_rule,
            tenant_tables,
            shared_tables: config
                .shared_tables
                .iter()
                .map(|table| table.to_ascii_lowercase())
                .collect(),
        }
    }

    /// Fail when the rule refuses `sql` on `connection`, read in `driver`'s dialect.
    pub(crate) fn check(
        &self,
        connection: &str,
        sql: &str,
        driver: laravel::db::Driver,
    ) -> laravel::Result<()> {
        if connection != self.central || self.tenant_tables.is_empty() {
            return Ok(());
        }
        let applies = match self.rule {
            CentralTableRule::WhileInTenantScope => tenancy::in_tenant_scope(),
            _ => true,
        };
        if !applies {
            return Ok(());
        }

        // A declared table's name as a word or quoted identifier anywhere in the statement, in
        // every reading of the dialect: a column or alias of the same name counts too, which is
        // the safe side. A statement the lexer can't classify can't be checked, so it's refused.
        let dialect = Dialect::of(driver);
        if has_unreadable(sql, dialect) {
            return Err(TenancyError::TenantTableOnCentral {
                table: "(a statement the package can't read)".to_owned(),
                connection: connection.to_owned(),
            }
            .into_error());
        }
        // Inside a tenant scope only: central code (such as a central migration's `DO` block) is
        // left alone under `CentralTableRule::Always`.
        if tenancy::in_tenant_scope() && crate::sql::runs_dynamic_sql(sql, dialect) {
            return Err(TenancyError::TenantTableOnCentral {
                table: "(SQL run from a string: `DO`, `PREPARE`, `EXECUTE` or `DEALLOCATE`)"
                    .to_owned(),
                connection: connection.to_owned(),
            }
            .into_error());
        }
        let mut tables: Vec<&String> = self.tenant_tables.iter().collect();
        tables.sort();
        for table in tables {
            let exempt =
                self.rule == CentralTableRule::Always && self.shared_tables.contains(table);
            if !exempt && mentions(sql, dialect, table) {
                return Err(TenancyError::TenantTableOnCentral {
                    table: table.clone(),
                    connection: connection.to_owned(),
                }
                .into_error());
            }
        }
        Ok(())
    }
}

/// Fail unless [`TenancyConfig::unscoped_connection`] is one that only code outside every scope
/// is left on: `default`, the application's default connection, and no other.
pub(crate) fn check_unscoped(config: &TenancyConfig, default: &str) -> laravel::Result<()> {
    let Some(connection) = &config.unscoped_connection else {
        return Ok(());
    };
    let reason = if config.mode != crate::Mode::Database {
        "it needs database-per-tenant mode, where a scope has a connection of its own"
    } else if connection != default {
        "it must be the application's default connection, which code outside every scope uses"
    } else if config
        .central_connection
        .as_ref()
        .is_none_or(|central| central == connection)
    {
        "`central_connection` must name another connection, for central work"
    } else if *connection == config.template_connection {
        "it's the template connection"
    } else {
        return Ok(());
    };
    Err(TenancyError::UnscopedConnection {
        connection: connection.clone(),
        reason,
    }
    .into_error())
}
