//! `tenancy:install`: write the files a new application needs for tenancy.
//!
//! The package's [`TenancyServiceProvider`](crate::TenancyServiceProvider) refuses to boot an
//! application whose tenancy isn't configured yet, and the framework boots every provider before
//! it runs a command, so the installer comes on its own provider, [`Installer`], which registers
//! only `tenancy:install` and checks nothing:
//!
//! ```no_run
//! laravel::Application::configure().with_providers(|providers| {
//!     providers.add(laravel_rust_tenancy::install::Installer);
//! });
//! ```
//!
//! ```bash
//! cargo run -- tenancy:install
//! ```
//!
//! It writes `src/tenancy.rs`, with the tenant model, its finder, the configuration and a
//! `configure` function that adds the real provider, and the central migration for the tenants'
//! table in `database/tenancy_migrations`, registered with the framework's module-level
//! `migrations!`. It never overwrites a file: if any of them exists, it writes none. Then it
//! prints the one line to change in the application and the environment to set. Remove
//! `Installer` afterwards.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use laravel::config::{Config, Env};
use laravel::console::{Console, clap, command};
use laravel::container::Registrar;
use laravel::db::Driver;
use laravel::foundation::ServiceProvider;

/// The provider that registers `tenancy:install`, for an application not yet set up for
/// tenancy. It checks nothing at boot. Remove it once `src/tenancy.rs` is in place.
#[derive(Debug, Clone, Copy, Default)]
pub struct Installer;

impl ServiceProvider for Installer {
    fn config(&self, _config: &mut Config, _env: &Env) {}

    fn register(&self, app: &mut Registrar) {
        app.commands().add::<Install>();
    }
}

/// Write `src/tenancy.rs` and the tenants' central migration (`tenancy:install`).
#[derive(Debug, clap::Parser)]
#[command(name = "tenancy:install")]
pub struct Install {
    /// The tenant model's name.
    #[arg(long, default_value = "Team", value_name = "NAME")]
    model: String,
    /// The finder's name. Defaults to the model's name with an `s`.
    #[arg(long, value_name = "NAME")]
    finder: Option<String>,
    /// The tenants' central table. Defaults to the model's name in snake case with an `s`.
    #[arg(long, value_name = "TABLE")]
    table: Option<String>,
    /// The column that holds each tenant's key.
    #[arg(long, default_value = "slug", value_name = "COLUMN")]
    key: String,
    /// Single-database mode: every tenant's rows in the central database.
    #[arg(long)]
    single_database: bool,
    /// The tenant databases' name prefix (database-per-tenant mode). `TENANCY_DATABASE_PREFIX`
    /// overrides it at run time.
    #[arg(long, default_value = "tenant_", value_name = "PREFIX")]
    prefix: String,
    /// A host that serves the central application. Repeat for more. `TENANCY_CENTRAL_DOMAINS`
    /// overrides them at run time.
    #[arg(long = "central-domain", value_name = "HOST", default_values_t = ["localhost".to_owned()])]
    central_domains: Vec<String>,
    /// Print what it would write, and write nothing.
    #[arg(long)]
    dry_run: bool,
}

/// What the generated code is built from, checked.
#[derive(Debug)]
struct Plan {
    model: String,
    finder: String,
    table: String,
    key: String,
    database: bool,
    prefix: String,
    central_domains: Vec<String>,
    central: String,
    driver: Driver,
}

fn refuse(what: &str, value: &str, rule: &str) -> laravel::Error {
    laravel::Error::msg(format!("{what} `{value}` {rule}"))
}

/// `UpperCamelCase`: an ASCII letter in upper case, then ASCII letters and digits.
fn type_name(what: &str, value: &str) -> laravel::Result<()> {
    let mut chars = value.chars();
    if chars.next().is_some_and(|c| c.is_ascii_uppercase())
        && chars.all(|c| c.is_ascii_alphanumeric())
        && value.len() <= 64
    {
        Ok(())
    } else {
        Err(refuse(
            what,
            value,
            "must be an upper-case ASCII letter, then ASCII letters and digits",
        ))
    }
}

/// `snake_case`: a lower-case ASCII letter, then lower-case letters, digits and `_`.
fn snake_name(what: &str, value: &str) -> laravel::Result<()> {
    let mut chars = value.chars();
    if chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && value.len() <= 63
    {
        Ok(())
    } else {
        Err(refuse(
            what,
            value,
            "must be a lower-case ASCII letter, then lower-case letters, digits and `_`",
        ))
    }
}

fn snake_case(name: &str) -> String {
    let mut snake = String::new();
    for (index, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if index > 0 {
                snake.push('_');
            }
            snake.push(c.to_ascii_lowercase());
        } else {
            snake.push(c);
        }
    }
    snake
}

impl Install {
    fn plan(self) -> laravel::Result<Plan> {
        type_name("the model's name", &self.model)?;
        let finder = self.finder.unwrap_or_else(|| format!("{}s", self.model));
        type_name("the finder's name", &finder)?;
        if finder == self.model {
            return Err(refuse(
                "the finder's name",
                &finder,
                "must differ from the model's",
            ));
        }
        let table = self
            .table
            .unwrap_or_else(|| format!("{}s", snake_case(&self.model)));
        snake_name("the table", &table)?;
        snake_name("the key column", &self.key)?;
        if ["id", "name", "database_identity"].contains(&self.key.as_str()) {
            return Err(refuse(
                "the key column",
                &self.key,
                "is a column the model already has",
            ));
        }
        let database = !self.single_database;
        if database {
            if self.prefix.is_empty() {
                return Err(refuse(
                    "the prefix",
                    &self.prefix,
                    "must not be empty in database-per-tenant mode",
                ));
            }
            crate::config::check_database_prefix(&self.prefix)?;
        }
        if self.central_domains.is_empty() {
            return Err(laravel::Error::msg("name at least one --central-domain"));
        }
        for domain in &self.central_domains {
            let valid = !domain.is_empty()
                && domain
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == ':');
            if !valid {
                return Err(refuse(
                    "the central domain",
                    domain,
                    "must be a host: ASCII letters, digits, `.`, `-` and a `:port`",
                ));
            }
        }
        let central = laravel::config().database.default.clone();
        let driver = laravel::db::manager().connection(&central)?.driver();
        if driver == Driver::MariaDb {
            return Err(laravel::Error::msg(
                "the default connection is MariaDB, which the package doesn't support",
            ));
        }
        Ok(Plan {
            model: self.model,
            finder,
            table,
            key: self.key,
            database,
            prefix: self.prefix,
            central_domains: self.central_domains,
            central,
            driver,
        })
    }
}

#[command]
impl Install {
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "commands are async; this one only writes files"
    )]
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        let dry_run = self.dry_run;
        let plan = self.plan()?;
        let base = laravel::config().app.base_path.clone();
        let migration = format!(
            "database/tenancy_migrations/{}_create_{}_table.rs",
            laravel::now().strftime("%Y_%m_%d_%H%M%S"),
            plan.table
        );
        let files = [
            ("src/tenancy.rs".to_owned(), tenancy_module(&plan)),
            (migration, table_migration(&plan)),
        ];

        // Nothing is overwritten: if the module is there, or a migration for the table under
        // any date, nothing is written.
        let mut existing = Vec::new();
        if base.join("src/tenancy.rs").exists() {
            existing.push("src/tenancy.rs".to_owned());
        }
        let suffix = format!("_create_{}_table.rs", plan.table);
        if let Ok(entries) = std::fs::read_dir(base.join("database/tenancy_migrations")) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with(&suffix) {
                    existing.push(format!("database/tenancy_migrations/{name}"));
                }
            }
        }
        if !existing.is_empty() {
            existing.sort();
            console.error(format!(
                "Not installed, nothing was written: {} {} there already.",
                existing.join(" and "),
                if existing.len() == 1 { "is" } else { "are" }
            ));
            return Ok(1);
        }
        if dry_run {
            for (path, contents) in &files {
                console.line(format!("// {path}\n{contents}"));
            }
            console.info("Dry run: nothing was written.");
            return Ok(0);
        }
        let mut written = Vec::new();
        for (path, contents) in &files {
            if let Err(error) = write_new(&base, path, contents) {
                // Take back what this run wrote, so a second run starts clean.
                for path in written {
                    let _ = std::fs::remove_file(base.join::<&str>(path));
                }
                return Err(error);
            }
            console.success(format!("Wrote `{path}`."));
            written.push(path.as_str());
        }
        console.line(next_steps(&plan));
        Ok(0)
    }
}

/// Create `base/path`, failing if it exists.
fn write_new(base: &Path, path: &str, contents: &str) -> laravel::Result<()> {
    use std::io::Write as _;
    let file: PathBuf = base.join(path);
    let write = || {
        std::fs::create_dir_all(file.parent().expect("the path has a directory"))?;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file)?
            .write_all(contents.as_bytes())
    };
    write().map_err(|error| laravel::Error::msg(format!("failed to write `{path}`: {error}")))
}

#[expect(clippy::too_many_lines, reason = "one template, top to bottom")]
fn tenancy_module(plan: &Plan) -> String {
    let Plan {
        model,
        finder,
        table,
        key,
        database,
        prefix,
        central_domains,
        ..
    } = plan;
    let domains = central_domains.join(",");
    let mut out = String::new();
    let _ = write!(
        out,
        r"//! Multi-tenancy, as `tenancy:install` wrote it: the tenant model and its finder, the
//! central migration for the `{table}` table, and the configuration. Read
//! https://jonobuilds.github.io/laravel-rust-tenancy/guide/how-isolation-works before writing
//! tenant code.

"
    );
    if *database {
        out.push_str("use laravel::config::cache::StoreConfig;\n");
    }
    out.push_str(
        "use laravel::foundation::ApplicationBuilder;\nuse laravel::model::model;\nuse laravel_rust_tenancy::migrations::TenantMigrations;\n",
    );
    if *database {
        out.push_str("use laravel_rust_tenancy::{\n    Mode, StoredIdentity, TenancyConfig, TenancyServiceProvider, Tenant, Tenants, tenant_finder,\n};\n");
    } else {
        out.push_str("use laravel_rust_tenancy::{\n    Mode, TenancyConfig, TenancyServiceProvider, Tenant, Tenants, tenant_finder,\n};\n");
    }
    let _ = write!(
        out,
        r#"
// The central migrations tenancy needs, in `database/tenancy_migrations`, as
// `central_migrations()`.
laravel::db::migrations!(fn central_migrations = "database/tenancy_migrations");

/// A tenant: a row in the central `{table}` table. `{key}` is its tenant key: `[a-z0-9_-]`,
/// 1 to 64 characters.
#[model(table = {table:?})]
pub struct {model} {{
    pub id: i64,
    pub {key}: String,
    pub name: String,
"#
    );
    if *database {
        out.push_str(
            "    /// The identity of the tenant's database, stored when it's provisioned. A request is\n    /// served only a database whose marker carries this identity.\n    pub database_identity: Option<String>,\n",
        );
    }
    let _ = write!(
        out,
        r"}}

impl Tenant for {model} {{
    fn tenant_key(&self) -> String {{
        self.{key}.clone()
    }}
"
    );
    if *database {
        out.push_str(
            "\n    fn database_identity(&self) -> StoredIdentity {\n        StoredIdentity::from_column(self.database_identity.clone())\n    }\n",
        );
    }
    out.push_str("}\n\n");
    if *database {
        let _ = write!(
            out,
            "tenant_finder!(\n    /// Finds tenants by `{key}`, walks them in `{key}` order for the `tenants:*` commands, and\n    /// stores each one's database identity.\n    pub {finder}, {model}, {key}, identity = database_identity\n);\n"
        );
    } else {
        let _ = write!(
            out,
            "tenant_finder!(\n    /// Finds tenants by `{key}`, and walks them in `{key}` order for the `tenants:*` commands.\n    pub {finder}, {model}, {key}\n);\n"
        );
    }
    let _ = write!(
        out,
        r#"
/// The migrations every tenant database gets, with `tenants:migrate`. Write each one in
/// `database/tenant_migrations` and add it here:
///
/// ```ignore
/// TenantMigrations::new().add(
///     "2026_01_01_000001_create_projects_table",
///     laravel_rust_tenancy::tenant_migration!(create_projects_table::migrate),
/// )
///
/// #[path = "../database/tenant_migrations/2026_01_01_000001_create_projects_table.rs"]
/// mod create_projects_table;
/// ```
#[must_use]
pub fn tenant_migrations() -> TenantMigrations {{
    TenantMigrations::new()
}}

/// Add tenancy to the application: the package's provider, the central migrations, the
/// configuration, and the finder.
pub fn configure(app: ApplicationBuilder) -> ApplicationBuilder {{
    app.with_providers(|providers| {{
        providers.add(TenancyServiceProvider);
    }})
    .with_migrations(central_migrations())
    .with_config(|config, env| {{
        // The connection DATABASE_URL defines: the central database.
        let central = config.database.default.clone();
"#
    );
    if *database {
        out.push_str(
            r#"        // Tenant connections are copies of this template, each with its tenant's database.
        if let Some(template) = config.database.connections.get(&central).cloned() {
            config.database.add_connection("tenant_template", template);
        }
        // Framework drivers stay on the central connection (the rest are in the environment).
        config.queue.batches.connection = Some(central.clone());
        // The default cache store must keep tenants apart.
        config.cache.add_store(
            "tenant",
            StoreConfig::custom(laravel_rust_tenancy::cache::MEMORY_DRIVER),
        );
        config.cache.default = "tenant".into();

"#,
        );
    }
    // `sqlite_directory` must be absolute: the application's base path, read before the
    // tenancy section is borrowed.
    let base_path = if *database && plan.driver == Driver::Sqlite {
        "let base_path = config.app.base_path.clone();\n        "
    } else {
        ""
    };
    let mode = if *database {
        "Mode::Database"
    } else {
        "Mode::SingleDatabase"
    };
    let _ = write!(
        out,
        r#"        {base_path}let tenancy = config.section_mut::<TenancyConfig>();
        tenancy.mode = {mode};
        tenancy.central_connection = Some(central);
        // Hosts that serve the central application, comma-separated.
        tenancy.central_domains = env
            .get::<String>("TENANCY_CENTRAL_DOMAINS")
            .unwrap_or_else(|| {domains:?}.into())
            .split(',')
            .map(str::trim)
            .filter(|domain| !domain.is_empty())
            .map(str::to_owned)
            .collect();
"#
    );
    if *database {
        let _ = write!(
            out,
            r#"        tenancy.database_prefix = env
            .get("TENANCY_DATABASE_PREFIX")
            .unwrap_or_else(|| {prefix:?}.into());
"#
        );
        if plan.driver == Driver::Sqlite {
            out.push_str(
                "        // One SQLite file per tenant, in this directory (an absolute path).\n        tenancy.sqlite_directory = std::path::absolute(base_path.join(\"database/tenants\")).ok();\n",
            );
        }
    }
    let _ = write!(
        out,
        r"    }})
    .with_services(|app| {{
        app.instance(Tenants::new({finder}));
        app.instance(tenant_migrations());
    }})
}}
"
    );
    out
}

fn table_migration(plan: &Plan) -> String {
    let Plan { table, key, .. } = plan;
    let identity = if plan.database {
        "\n            table.string(\"database_identity\").length(64).nullable();"
    } else {
        ""
    };
    format!(
        r#"use laravel::db::AnyTransaction;

/// The tenants: one row each, found by `{key}`.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {{
    tx.schema()
        .create({table:?}, |table| {{
            table.id();
            table.string({key:?}).length(64).unique();
            table.string("name");{identity}
        }})
        .await?;
    Ok(())
}}
"#
    )
}

fn next_steps(plan: &Plan) -> String {
    let mut out = String::from(
        "\nNext:\n\n1. In the application's builder, replace `providers.add(laravel_rust_tenancy::install::Installer)` and pass the builder to `tenancy::configure`, with `mod tenancy;` beside it:\n\n       tenancy::configure(Application::configure() /* … */)\n",
    );
    if plan.driver == Driver::Sqlite && plan.database {
        out.push_str(
            "\n   Create the `database/tenants` directory for the tenants' SQLite files.\n",
        );
    }
    if plan.database {
        let central = &plan.central;
        let _ = write!(
            out,
            "\n2. Database-per-tenant mode refuses to boot until every database-backed framework driver names the central connection. Add to `.env`:\n\n       DB_CACHE_CONNECTION={central}\n       DB_QUEUE_CONNECTION={central}\n       DB_QUEUE_FAILED_CONNECTION={central}\n       DB_FEATURE_CONNECTION={central}\n       DB_WORKFLOW_CONNECTION={central}\n       SESSION_CONNECTION={central}\n\n3. Run the central migrations, add a {model}, and create its database:\n\n       cargo run -- migrate\n       cargo run -- tenants:create-database --migrate\n",
            model = plan.model
        );
    } else {
        let _ = write!(
            out,
            "\n2. Run the central migrations:\n\n       cargo run -- migrate\n\n   In single-database mode, every tenant table needs a `tenant_id` column (`TenancyConfig::tenant_column`): see https://jonobuilds.github.io/laravel-rust-tenancy/single-database\n"
        );
    }
    out.push_str(
        "\nIf `.env` has no `APP_KEY`, generate one: the `web` route group needs it, and every request there fails without it.\n\n       cargo run -- key:generate\n",
    );
    out.push_str(
        "\nThen route tenant requests through `InitializeTenancy`: https://jonobuilds.github.io/laravel-rust-tenancy/guide/quick-start\n",
    );
    out
}
