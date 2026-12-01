//! The central-connection rule for database-per-tenant mode. See [`CentralTableRule`].

use std::collections::HashSet;

use crate::models::registered_tenant_tables;
use crate::sql::{normalise, referenced_tables};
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

    /// Fail when the rule refuses `sql` on `connection`.
    pub(crate) fn check(&self, connection: &str, sql: &str) -> laravel::Result<()> {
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

        for table in referenced_tables(&normalise(sql)) {
            let exempt =
                self.rule == CentralTableRule::Always && self.shared_tables.contains(&table);
            if self.tenant_tables.contains(&table) && !exempt {
                return Err(TenancyError::TenantTableOnCentral {
                    table,
                    connection: connection.to_owned(),
                }
                .into_error());
            }
        }
        Ok(())
    }
}
