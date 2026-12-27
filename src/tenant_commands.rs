//! Run the application's own console commands as tenants: `tenants:run`.
//!
//! Register each command that should run per tenant with [`TenantCommands`], and register that
//! as a service:
//!
//! ```no_run
//! use laravel::Application;
//! use laravel::console::{Console, clap, command};
//! use laravel_rust_tenancy::tenant_commands::TenantCommands;
//!
//! /// Send each user of the current tenant their weekly digest.
//! #[derive(clap::Parser)]
//! #[command(name = "digest:send")]
//! struct SendDigest {
//!     /// Only list who would get one.
//!     #[arg(long)]
//!     dry_run: bool,
//! }
//!
//! #[command]
//! impl SendDigest {
//!     async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
//!         let tenant = laravel_rust_tenancy::tenancy::require_key()?;
//!         console.line(format!("digests for {tenant}"));
//!         Ok(0)
//!     }
//! }
//!
//! let app = Application::configure()
//!     .with_services(|app| {
//!         app.instance(TenantCommands::new().add::<SendDigest>());
//!     })
//!     .create();
//! ```
//!
//! Then `tenants:run digest:send -- --dry-run` runs it in every tenant's scope, one tenant at a
//! time, and `--tenant=acme --tenant=globex` picks tenants. The command's own arguments go after
//! `--`.
//!
//! **Only registered commands run.** `tenants:run` refuses any other name, so a command that
//! doesn't expect a tenant can't be run "as" one by mistake, and it refuses the package's own
//! `tenants:*` commands, which choose their tenants themselves. A command registered only here,
//! and not with the application's own commands, can't be run without a tenant at all.
//!
//! The command runs in this process, inside [`TenantEntry::run`], with the tenant's connection as
//! the default in database-per-tenant mode: the same scope a request for the tenant gets. A
//! tenant whose scope can't be entered, such as one that isn't ready, is reported as failed and
//! the command doesn't run for it.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;

use laravel::console::{Command, Console, clap, command};
use laravel::container::Inject;

use crate::{TenantEntry, TenantKey, Tenants};

/// A boxed future that may borrow.
type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Runs a registered command with parsed arguments.
type RunFn =
    for<'a> fn(clap::ArgMatches, &'a mut Console) -> BoxFuture<'a, laravel::Result<Outcome>>;

/// What running a command as one tenant did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// The command ran and exited with this status.
    Ran(u8),
    /// The command's isolation lock was held, so it didn't run; this is its isolated exit code.
    Skipped(u8),
}

struct Registered {
    definition: fn() -> clap::Command,
    isolated: fn(&clap::ArgMatches) -> bool,
    run: RunFn,
}

/// The application's commands that `tenants:run` may run as tenants.
///
/// Register it as a service with the commands added. See the [module](self) documentation.
#[derive(Default)]
pub struct TenantCommands {
    commands: BTreeMap<String, Registered>,
}

impl std::fmt::Debug for TenantCommands {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.commands.keys()).finish()
    }
}

impl TenantCommands {
    /// No commands.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Allow `tenants:run` to run `C` as tenants, under its own name. Adding a second command
    /// with the same name replaces the first.
    #[must_use]
    pub fn add<C: Command>(mut self) -> Self {
        let name = C::command().get_name().to_owned();
        self.commands.insert(
            name,
            Registered {
                definition: definition::<C>,
                isolated: isolated::<C>,
                run: |matches, console| Box::pin(run::<C>(matches, console)),
            },
        );
        self
    }

    /// The commands `tenants:run` runs without being told: ones of the framework's, whose types
    /// are private, that act on the default connection.
    fn always() -> Self {
        Self::new().add::<PruneTokens>()
    }

    /// The registered commands' names, in order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.commands.keys().map(String::as_str)
    }
}

/// Delete the tenant's expired personal access tokens: the framework's `auth:prune-tokens`, for
/// `tenants:run`.
#[derive(Debug, clap::Parser)]
#[command(name = "auth:prune-tokens")]
struct PruneTokens {
    /// Delete tokens that expired more than this many hours ago.
    #[arg(long, default_value_t = 24, value_name = "HOURS")]
    hours: u32,
}

#[command]
impl PruneTokens {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        // In a single database the one table holds every tenant's tokens, and names no tenant.
        crate::provisioning::require_database_mode("tenants:run auth:prune-tokens")?;
        let before = laravel::now()
            .timestamp()
            .checked_sub(std::time::Duration::from_secs(
                u64::from(self.hours) * 60 * 60,
            ))
            .unwrap_or(laravel::time::Timestamp::MIN);
        let deleted = laravel::db::table("personal_access_tokens")
            .filter(laravel::db::col("expires_at").lt(before))
            .delete()
            .await?;
        console.line(format!("{deleted} expired personal access tokens deleted."));
        Ok(())
    }
}

/// `C`'s arguments, with `--isolated[=<CODE>]` for an `isolatable` or `isolated` command, as the
/// framework's own registration adds it.
fn definition<C: Command>() -> clap::Command {
    let definition = C::command();
    if C::ISOLATION.is_none() {
        return definition;
    }
    definition.arg(
        clap::Arg::new("isolated")
            .long("isolated")
            .help("Do not run the command if another instance of the command is already running")
            .value_name("CODE")
            .num_args(0..=1)
            .require_equals(true)
            .value_parser(clap::value_parser!(u8)),
    )
}

/// Runs `C` with `matches`, inside the tenant's scope, holding its isolation lock as the
/// framework's console does for an `isolated` command, or an `isolatable` one run with
/// `--isolated`. The lock has the framework's name, and is taken through the default cache store
/// inside the tenant's scope, so with a `TenantStore` default each tenant has its own: one
/// tenant's run doesn't skip another's, and a central run of the same command doesn't skip either.
async fn run<C: Command>(
    matches: clap::ArgMatches,
    console: &mut Console,
) -> laravel::Result<Outcome> {
    let command = C::from_arg_matches(&matches)?;
    let Some(isolation) =
        C::ISOLATION.filter(|isolation| isolation.by_default || matches.contains_id("isolated"))
    else {
        return Command::handle(command, console).await.map(Outcome::Ran);
    };

    let name = C::command().get_name().to_owned();
    let mut key = format!("framework/command:{}:{name}", name.len());
    if let Some(id) = command.isolatable_id() {
        key.push(':');
        key.push_str(&id);
    }
    let lock = laravel::cache::lock(&key, command.isolated_for())?;
    if let Some(code) = lock.get(|| Command::handle(command, &mut *console)).await? {
        return Ok(Outcome::Ran(code));
    }

    console.line(format!("The [{name}] command is already running."));
    Ok(Outcome::Skipped(
        matches
            .get_one::<u8>("isolated")
            .copied()
            .unwrap_or(isolation.exit_code),
    ))
}

/// Whether `C` runs isolated with `matches`.
fn isolated<C: Command>(matches: &clap::ArgMatches) -> bool {
    C::ISOLATION.is_some_and(|isolation| isolation.by_default || matches.contains_id("isolated"))
}

/// Run one of the application's registered tenant commands in each selected tenant's scope.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:run")]
pub struct RunForTenants {
    /// The command to run, as registered with `TenantCommands`.
    #[arg(value_name = "COMMAND")]
    command: String,
    /// Only this tenant, by key. Repeat it for several. Every tenant without it.
    #[arg(long = "tenant", value_name = "KEY")]
    tenants: Vec<String>,
    /// How many tenants to read at a time, when running for every tenant.
    #[arg(long, value_name = "COUNT", default_value = "100")]
    chunk: NonZeroUsize,
    /// Stop at the first tenant that fails, instead of continuing with the rest.
    #[arg(long)]
    stop_on_failure: bool,
    /// The command's own arguments and options, after `--`.
    #[arg(last = true, value_name = "ARGS")]
    arguments: Vec<OsString>,
}

#[command]
impl RunForTenants {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        if self.command.starts_with("tenants:") {
            console.error(format!(
                "`{}` is one of the package's commands, which choose their tenants themselves; run it directly",
                self.command
            ));
            return Ok(1);
        }
        let registry = laravel::resolve::<TenantCommands>().await.ok();
        let always = TenantCommands::always();
        let registered = registry
            .as_deref()
            .and_then(|registry| registry.commands.get(&self.command))
            .or_else(|| always.commands.get(&self.command));
        let Some(registered) = registered else {
            let Some(registry) = &registry else {
                console.error(
                    "No tenant commands are registered. Register a `TenantCommands` service with the commands `tenants:run` may run.",
                );
                return Ok(1);
            };
            let names: Vec<&str> = registry.names().collect();
            console.error(format!(
                "`{}` isn't registered with `TenantCommands`, so it can't run as a tenant. Registered: {}",
                self.command,
                if names.is_empty() {
                    "none".to_owned()
                } else {
                    names.join(", ")
                }
            ));
            return Ok(1);
        };

        // Parse the command's arguments once, before touching any tenant.
        let matches = match (registered.definition)()
            .no_binary_name(true)
            .try_get_matches_from(&self.arguments)
        {
            Ok(matches) => matches,
            Err(error) => {
                console.error(format!("{}: {}", self.command, error.render()));
                return Ok(2);
            }
        };

        if (registered.isolated)(&matches) && shared_isolation_locks()? {
            console.warn(format!(
                "The default cache store isn't per tenant, so every tenant shares `{}`'s isolation \
                 lock: one tenant's run skips the others'. Make a `TenantStore` the default store.",
                self.command
            ));
        }

        let mut run = Run {
            command: registered.run,
            matches,
            stop_on_failure: self.stop_on_failure,
            succeeded: 0,
            skipped: Vec::new(),
            failed: Vec::new(),
        };

        if self.tenants.is_empty() {
            let mut walk = tenants.walk(self.chunk);
            'walk: while let Some(chunk) = walk.next_chunk().await? {
                for entry in chunk {
                    if !run.one(&entry, console).await {
                        break 'walk;
                    }
                }
            }
        } else {
            // Every key is checked before any tenant runs.
            let keys = self
                .tenants
                .iter()
                .map(TenantKey::parse)
                .collect::<laravel::Result<Vec<_>>>()?;
            for key in keys {
                if let Some(entry) = tenants.find(&key).await? {
                    if !run.one(&entry, console).await {
                        break;
                    }
                } else {
                    console.error(format!("{key}: no such tenant"));
                    run.failed.push(key.to_string());
                    if run.stop_on_failure {
                        break;
                    }
                }
            }
        }

        Ok(run.finish(&self.command, console))
    }
}

/// Whether the default cache store would give every tenant the same isolation lock.
fn shared_isolation_locks() -> laravel::Result<bool> {
    let drivers = crate::config::with_config(|tenancy| tenancy.tenant_cache_drivers.clone())?;
    Ok(crate::boot_check::shared_default_cache_store(&laravel::config(), &drivers).is_some())
}

/// One `tenants:run`'s progress.
struct Run {
    command: RunFn,
    matches: clap::ArgMatches,
    stop_on_failure: bool,
    succeeded: usize,
    /// Tenants whose isolation lock was held, with an isolated exit code of 0.
    skipped: Vec<String>,
    failed: Vec<String>,
}

impl Run {
    /// Run the command as `entry`. Returns whether to go on.
    async fn one(&mut self, entry: &TenantEntry, console: &mut Console) -> bool {
        let key = entry.key().to_string();
        console.line(format!("{key}:"));
        let mut outcome = Outcome::Ran(0);
        let command = self.command;
        let matches = self.matches.clone();
        let result = entry
            .run(async {
                outcome = command(matches, &mut *console).await?;
                Ok(())
            })
            .await;
        match (result, outcome) {
            (Ok(()), Outcome::Ran(0)) => {
                self.succeeded += 1;
                true
            }
            (Ok(()), Outcome::Skipped(0)) => {
                self.skipped.push(key);
                true
            }
            (Ok(()), Outcome::Ran(code) | Outcome::Skipped(code)) => {
                console.error(format!("{key}: exited with status {code}"));
                self.failed.push(key);
                !self.stop_on_failure
            }
            (Err(error), _) => {
                console.error(format!("{key}: failed: {error}"));
                self.failed.push(key);
                !self.stop_on_failure
            }
        }
    }

    fn finish(self, command: &str, console: &mut Console) -> u8 {
        use std::fmt::Write as _;
        if self.succeeded == 0 && self.skipped.is_empty() && self.failed.is_empty() {
            console.info("No tenants.");
            return 0;
        }
        let mut message = format!(
            "Ran `{command}` for {} tenants, {} failed.",
            self.succeeded,
            self.failed.len()
        );
        if !self.skipped.is_empty() {
            let _ = write!(
                message,
                " Skipped, already running: {}.",
                self.skipped.join(", ")
            );
        }
        if self.failed.is_empty() {
            console.success(message);
            0
        } else {
            console.error(format!("{message} Failed: {}", self.failed.join(", ")));
            1
        }
    }
}
