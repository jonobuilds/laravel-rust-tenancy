//! Accounts whose tenant is gone and that are still to be dropped.
//!
//! `DROP USER` and `DROP ROLE` name an account, and one sent by a process that lost the tenant's
//! lock can reach the server late, when the tenant has been made again under its key. So before
//! an account is dropped its credentials row is retired: it stops being the tenant's, in the
//! transaction that holds the tenant's lock, which can't commit once the lock is lost. A tenant
//! made again then finds no account and gets one with a new random name, which no statement on its
//! way can name.
//!
//! A retired row has [`RETIRED`] and the user name where the tenant's key was, which no key can
//! be, and the key in the place of the password, which nothing needs any more. It goes once its
//! account has been dropped; until then `tenants:doctor` lists it.

use laravel::db::{Connection, Driver};

use crate::TenantKey;
use crate::config::with_config;
use crate::tenant_lock::CentralLock;

/// What a retired row's `tenant_key` begins with. Tenant keys have no capitals.
pub(super) const RETIRED: &str = "Retired:";

fn central() -> laravel::Result<Connection> {
    let name = with_config(crate::driver::central_connection_name)?;
    Ok(laravel::db::connection(&name)?.outside_transaction())
}

/// `sql` with `?` for its values, as `driver` numbers them. None is in a literal.
fn placed(driver: Driver, sql: &'static str) -> laravel::db::AssertSqlSafe<String> {
    if driver != Driver::Postgres {
        return laravel::db::AssertSqlSafe(sql.to_owned());
    }
    let mut placed = String::with_capacity(sql.len() + 16);
    for (number, part) in sql.split('?').enumerate() {
        if number > 0 {
            placed.push('$');
            placed.push_str(&number.to_string());
            placed.push_str("::text");
        }
        placed.push_str(part);
    }
    laravel::db::AssertSqlSafe(placed)
}

/// Retire the row of `key` that names `login`, delete the lock rows `also` names with `lock`'s
/// own, and release `lock`, the tenant's: all of it or, when the lock was lost, nothing.
pub(crate) async fn retire(
    mut lock: CentralLock,
    key: &TenantKey,
    login: &str,
    also: &[String],
) -> laravel::Result<()> {
    let transaction = lock.transaction();
    let sql = placed(
        transaction.driver(),
        "UPDATE tenant_database_users SET tenant_key = ?, password = ? \
         WHERE tenant_key = ? AND username = ?",
    );
    let updated = transaction
        .query(sql)
        .bind(format!("{RETIRED}{login}"))
        .bind(key.as_str())
        .bind(key.as_str())
        .bind(login.to_owned())
        .statement()
        .await;
    let error = match updated {
        Ok(updated) if updated.rows_affected() == 1 => match lock.commit_forgetting(also).await {
            Ok(()) => return Ok(()),
            Err(error) => error,
        },
        Ok(_) => {
            lock.release().await;
            laravel::Error::msg("its row was changed or removed meanwhile")
        }
        Err(error) => {
            lock.release().await;
            error
        }
    };
    // Only the answer may have been lost. Whoever gets the lock now finds the transaction ended.
    if laravel::db::is_lost_connection(&error)
        && let Ok(again) = crate::tenant_lock::acquire(crate::tenant_lock::roles(key)).await
    {
        let retired = of(key).await;
        again.release_forgetting(&[]).await;
        if retired.is_ok_and(|retired| retired.iter().any(|retired| retired == login)) {
            return Ok(());
        }
    }
    Err(error)
}

/// Every retired account on the server in scope: its tenant's key and its user name.
pub(crate) async fn all() -> laravel::Result<Vec<(String, String)>> {
    let rows = central()?
        .query(
            "SELECT password AS tenant, username, server FROM tenant_database_users \
             WHERE tenant_key LIKE 'Retired:%' ORDER BY id",
        )
        .select()
        .await?;
    let server = crate::servers::current_name();
    let mut retired = Vec::new();
    for row in &rows {
        if row.try_get::<Option<String>>("server")? == server {
            retired.push((row.try_get("tenant")?, row.try_get("username")?));
        }
    }
    Ok(retired)
}

/// The retired accounts of `key` on the server in scope.
pub(crate) async fn of(key: &TenantKey) -> laravel::Result<Vec<String>> {
    Ok(all()
        .await?
        .into_iter()
        .filter(|(tenant, _)| tenant == key.as_str())
        .map(|(_, login)| login)
        .collect())
}

/// Forget the retired account `login`, once it's dropped.
pub(crate) async fn forget(login: &str) -> laravel::Result<()> {
    let central = central()?;
    let sql = placed(
        central.driver(),
        "DELETE FROM tenant_database_users WHERE tenant_key = ?",
    );
    central
        .query(sql)
        .bind(format!("{RETIRED}{login}"))
        .statement()
        .await?;
    Ok(())
}

/// Whether a credentials row's `tenant_key` is a retired one's.
pub(crate) fn is_retired(tenant_key: &str) -> bool {
    tenant_key.starts_with(RETIRED)
}

#[cfg(test)]
mod tests {
    use super::RETIRED;

    #[test]
    fn no_tenant_key_is_a_retired_row() {
        assert!(crate::TenantKey::parse(RETIRED).is_err());
        assert!(crate::TenantKey::parse(format!("{RETIRED}tenancy_u1")).is_err());
        // The longest user name fits the column.
        assert!(RETIRED.len() + 32 <= 64);
    }
}
