//! `migrate:fresh` that drops the tenants' databases too: see [`MigrateFresh`].
//!
//! The framework has no hook before or after the command, and replacing a command leaves no way to
//! run the one replaced. So this does what the framework's does in two parts: it drops the central
//! tables with the function the framework uses, then runs the framework's `migrate`.

use std::ffi::OsString;

use laravel::console::{Console, clap, command};
use laravel::container::Inject;
use laravel::db::{DatabaseManager, Migrations};
use laravel_workflow::console::{ConsoleInternals as _, Invoke};
use laravel_workflow::db::migrations::Migrator;
use laravel_workflow::db::migrations::database::drop_all;
use laravel_workflow::db::seeders::SeedersInternals as _;

use crate::Tenants;
use crate::config::with_config;
use crate::selection::{Selection, Targets};

/// Drop all tables and run every migration, after dropping every tenant's database.
///
/// It takes the place of the framework's `migrate:fresh` when
/// [`migrate_fresh_drops_tenants`](crate::TenancyConfig::migrate_fresh_drops_tenants) is set, in
/// database-per-tenant mode. It has the framework's options, asks for confirmation in production
/// as the framework's does, and then:
///
/// 1. drops every tenant's database as `tenants:drop-databases --force` does, with the same
///    checks, and every pending one as `tenants:pending-clear` does;
/// 2. drops the central tables and runs the framework's `migrate`.
///
/// If any tenant's database can't be dropped, it stops with status 1 and the central tables are
/// left as they are, so the tenants' rows still say which databases are left. With `--database`
/// naming a connection other than the central one, tenants aren't touched.
#[derive(Debug, clap::Parser)]
#[command(name = "migrate:fresh")]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each is an option on the command line"
)]
pub struct MigrateFresh {
    /// The database connection to use.
    #[arg(long, value_name = "CONNECTION")]
    database: Option<String>,
    /// Run without asking for confirmation in production.
    #[arg(long)]
    force: bool,
    /// Load this schema dump instead of the connection's.
    #[arg(long, value_name = "PATH")]
    schema_path: Option<String>,
    /// Load the schema dump without running any migrations.
    #[arg(long)]
    schema_only: bool,
    /// Run the default seeder after migrating.
    #[arg(long)]
    seed: bool,
    /// Run this seeder after migrating, instead of the default.
    #[arg(long, value_name = "SEEDER")]
    seeder: Option<String>,
    /// Leave the tenants' databases, as the framework's own command does.
    #[arg(long)]
    keep_tenants: bool,
}

#[command]
impl MigrateFresh {
    async fn handle(
        self,
        manager: Inject<DatabaseManager>,
        migrations: Inject<Migrations>,
        seeders: Inject<laravel::db::Seeders>,
        console: &mut Console,
    ) -> laravel::Result<u8> {
        // A misspelt seeder fails before anything is dropped, as in the framework's.
        if self.seed || self.seeder.is_some() {
            seeders.find(self.seeder.as_deref())?;
        }
        if !console.confirm_to_proceed(self.force).await? {
            return Ok(1);
        }
        let connection = match &self.database {
            Some(name) => manager.connection(name)?,
            None => manager.default_connection()?,
        };
        let migrator = Migrator {
            connection,
            migrations: &migrations,
        };
        // A database that doesn't exist has nothing to drop, and `migrate` offers to create it.
        #[cfg(any(feature = "postgres", feature = "mysql"))]
        if migrator.missing_database().await?.is_some() {
            return Ok(self.migrate(self.force, console).await);
        }

        let central = with_config(crate::driver::central_connection_name)?;
        if !self.keep_tenants
            && migrator.connection.name() == central
            && !drop_tenants(&migrator, console).await?
        {
            return Ok(1);
        }
        console.step("Dropping all tables...");
        drop_all(&migrator.connection).await?;
        Ok(self.migrate(true, console).await)
    }
}

impl MigrateFresh {
    /// Run the framework's `migrate` with this command's options.
    async fn migrate(&self, force: bool, console: &mut Console) -> u8 {
        let mut arguments = vec![OsString::from("migrate")];
        for (name, value) in [
            ("database", &self.database),
            ("schema-path", &self.schema_path),
            ("seeder", &self.seeder),
        ] {
            if let Some(value) = value {
                arguments.push(format!("--{name}={value}").into());
            }
        }
        for (name, given) in [
            ("--force", force),
            ("--schema-only", self.schema_only),
            ("--seed", self.seed),
        ] {
            if given {
                arguments.push(name.into());
            }
        }
        for (flag, given) in [
            ("--no-interaction", console.no_interaction),
            ("-q", console.is_quiet()),
            ("-v", console.is_verbose()),
            ("-v", console.is_very_verbose()),
            ("-v", console.is_debug()),
        ] {
            if given {
                arguments.push(flag.into());
            }
        }
        // On a console of its own, as the scheduler runs one: a console listens for signals for
        // one command at a time.
        let invoke = Invoke::current();
        if !console.is_captured() {
            return (invoke.0)(arguments, &mut Console::terminal()).await;
        }
        let mut captured = Console::captured();
        let code = (invoke.0)(arguments, &mut captured).await;
        let (output, errors) = captured.into_output();
        for line in output.lines() {
            console.line(line);
        }
        for line in errors.lines() {
            console.info(line);
        }
        code
    }
}

/// Drop every tenant's database and every pending one, and say whether none is left.
async fn drop_tenants(migrator: &Migrator<'_>, console: &mut Console) -> laravel::Result<bool> {
    let central = &migrator.connection;
    if !central.schema().has_table("migrations").await? {
        console.info("No migration has run, so there are no tenants to drop databases of.");
        return Ok(true);
    }
    console.step("Dropping tenants' databases...");
    let tenants = laravel::resolve::<Tenants>().await?;
    let targets = Targets::new(&tenants, &Selection::everyone())
        .await
        .map_err(unread)?;
    let (_, mut failed) = crate::commands::drop_each(&tenants, targets, true, console)
        .await
        .map_err(unread)?;
    if central.schema().has_table(crate::pending::TABLE).await? {
        let cleared = Box::pin(crate::pending::clear(None, false)).await?;
        for line in &cleared.done {
            console.line(line);
        }
        for line in &cleared.left {
            console.error(line);
        }
        failed += cleared.left.len();
    }
    if failed > 0 {
        console.error(format!(
            "{failed} databases weren't dropped, so the central tables are left as they are. \
             `--keep-tenants` drops the tables anyway."
        ));
    }
    Ok(failed == 0)
}

/// Why the tenants couldn't be walked, with the way past it: a half-migrated central database has
/// no table to read them from.
fn unread(error: laravel::Error) -> laravel::Error {
    error.context(
        "couldn't read the tenants to drop their databases, so the central tables are left as \
         they are; `--keep-tenants` drops the tables anyway",
    )
}
