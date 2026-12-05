//! The application's configuration.

use laravel::Application;
use laravel::config::cache::StoreConfig;
use laravel::foundation::ApplicationBuilder;
use laravel::routing::Router;
use laravel_rust_tenancy::broadcast::AuthorizeTenantChannels;
use laravel_rust_tenancy::deletion::TenantDeletions;
use laravel_rust_tenancy::middleware::{EnsureCentral, InitializeTenancy};
use laravel_rust_tenancy::resolvers::SubdomainResolver;
use laravel_rust_tenancy::settings::TenantSetting;
use laravel_rust_tenancy::signed::ValidateTenantSignature;
use laravel_rust_tenancy::{Mode, TenancyConfig, TenancyServiceProvider, TenantKey, Tenants};

use crate::commands::tenant_commands;
use crate::handlers;
use crate::models::Team;
use crate::tenants::{Teams, tenant_migrations, tenant_seeders};

// The central migrations in `database/migrations`, as `migrations()`.
laravel::db::migrations!(fn migrations = "database/migrations");

/// The proxies whose `X-Forwarded-*` headers the app trusts, from `TRUSTED_PROXIES`.
#[derive(Debug, Clone, Default)]
struct TrustedProxies(Vec<String>);

/// The application, for `main` and for tests.
pub fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        // Central migrations. Tenant migrations are registered with the package below.
        .with_migrations(migrations())
        // The package's central `tenant_settings` table: each team's own settings.
        .with_migrations(laravel_rust_tenancy::settings::migrations())
        // The package's central `tenant_deletions` table: teams scheduled for deletion.
        .with_migrations(laravel_rust_tenancy::deletion::migrations())
        // The package's central tables: the lock table (with tenant database accounts' table),
        // the pending databases' table, for `TENANCY_PENDING_POOL_SIZE`, and the registry of
        // database servers a team may be placed on (`tenants:server-add`).
        .with_migrations(laravel_rust_tenancy::tenant_users::migrations())
        .with_migrations(laravel_rust_tenancy::pending::migrations())
        .with_migrations(laravel_rust_tenancy::servers::migrations())
        .with_config(|config, env| {
            // `postgres` is the connection DATABASE_URL defines: the central database.
            let central = config.database.default.clone();
            // Tenant connections are copies of this template, each with its tenant's database.
            if let Some(template) = config.database.connections.get(&central).cloned() {
                config.database.add_connection("tenant_template", template);
            }
            // The one driver setting that has no environment variable (see .env.example).
            config.queue.batches.connection = Some(central.clone());
            // The default cache store must keep tenants apart in database-per-tenant mode.
            config.cache.add_store(
                "tenant",
                StoreConfig::custom(laravel_rust_tenancy::cache::MEMORY_DRIVER),
            );
            config.cache.default = "tenant".into();
            // Workflows keep each team's runs, wait tokens and unique keys apart.
            laravel_rust_tenancy::workflows::configure(config);

            let tenancy = config.section_mut::<TenancyConfig>();
            tenancy.mode = Mode::Database;
            tenancy.central_connection = Some(central);
            // Hosts that serve the central application, comma-separated: `localhost` by
            // default, or `saas.test` behind Laravel Herd. Every other host is a tenant's.
            tenancy.central_domains = env
                .get::<String>("TENANCY_CENTRAL_DOMAINS")
                .unwrap_or_else(|| "localhost".into())
                .split(',')
                .map(str::trim)
                .filter(|domain| !domain.is_empty())
                .map(str::to_owned)
                .collect();
            tenancy.database_prefix = env
                .get("TENANCY_DATABASE_PREFIX")
                .unwrap_or_else(|| "example_tenant_".into());
            // Databases made and migrated ahead of time, so a signup gets one by a rename
            // (PostgreSQL and SQLite). 0, the default, turns it off: signups create theirs.
            tenancy.pending_pool_size = env.get("TENANCY_PENDING_POOL_SIZE").unwrap_or(0);
            tenancy.pending_database_prefix = env
                .get("TENANCY_PENDING_DATABASE_PREFIX")
                .unwrap_or_else(|| "example_pending_".into());

            if let Some(proxies) = env.get::<String>("TRUSTED_PROXIES") {
                config.set(TrustedProxies(
                    proxies
                        .split(',')
                        .map(str::trim)
                        .filter(|proxy| !proxy.is_empty())
                        .map(str::to_owned)
                        .collect(),
                ));
            }
        })
        .with_middleware(|middleware, config| {
            // Behind a proxy that terminates HTTPS, such as Laravel Herd after `herd secure`,
            // the app only sees plain HTTP unless it trusts the proxy's `X-Forwarded-*` headers.
            // Signed URLs cover the scheme, so trust it: `TRUSTED_PROXIES=127.0.0.1` behind Herd.
            if let Some(TrustedProxies(proxies)) = config.get::<TrustedProxies>()
                && let Err(error) = middleware.try_trust_proxies(proxies)
            {
                eprintln!("TRUSTED_PROXIES: {error}");
            }
        })
        .with_services(|app| {
            app.instance(Tenants::new(Teams));
            app.instance(tenant_migrations());
            app.instance(tenant_seeders());
            // Commands `tenants:run` may run for each team.
            app.instance(tenant_commands());
            // What `tenants:delete-due` does once a team's database is dropped: delete its row
            // and its settings. It may run twice for one team, so deleting nothing is fine.
            app.instance(TenantDeletions::new(|key: TenantKey| async move {
                TenantSetting::query()
                    .filter(TenantSetting::tenant_key.eq(key.to_string()))
                    .delete()
                    .await?;
                Team::query()
                    .filter(Team::slug.eq(key.to_string()))
                    .delete()
                    .await?;
                Ok(())
            }));
        })
        .with_schedule(|schedule, _config| {
            // Keeps the pending pool full; with the pool off it has nothing to do.
            laravel_rust_tenancy::pending::schedule_top_up(schedule);
            // Every team's project count each morning, run as each team by `tenants:run`.
            schedule
                .command("tenants:run projects:count")
                .name("count every team's projects")
                .daily_at("06:00");
            // Teams whose grace period has passed (`tenants:schedule-deletion`), every hour, on
            // one server only.
            schedule
                .command("tenants:delete-due")
                .name("delete teams due for deletion")
                .hourly()
                .on_one_runner();
        })
        .with_routing(|routing, _config| {
            // These routes aren't in the `web` group: the example keeps no session, so it doesn't
            // need `BindSessionToTenant`. An application with routes in the `web` group adds it to
            // every group there, after `InitializeTenancy` or `EnsureCentral`: see the Sessions
            // page of the documentation.
            routing.routes(|route: &mut Router| {
                // Central routes: only on `localhost`, with tenancy suspended.
                route.middleware(EnsureCentral).group(|route| {
                    route.get("/", handlers::landing);
                    route.post("/signup", handlers::signup);
                });

                // Tenant routes: `acme.localhost` is the tenant `acme`. An unknown team is a 404.
                route
                    .middleware(InitializeTenancy::new(SubdomainResolver::new(), Teams))
                    .group(|route| {
                        route.get("/projects", handlers::projects);
                        route.post("/projects", handlers::create_project);
                        route.get("/visits", handlers::visits);
                        route.get("/settings", handlers::settings);
                        route.post("/settings", handlers::update_settings);
                        route.get("/export", handlers::export);
                        route.get("/share", handlers::share);
                        // Echo's subscription check for this team's channels only.
                        route.middleware(AuthorizeTenantChannels).group(|route| {
                            route.post("/tenant/broadcasting/auth", handlers::tenant_channels());
                        });
                        // Only a URL signed for this team opens it.
                        route.middleware(ValidateTenantSignature).group(|route| {
                            route.get("/shared", handlers::shared);
                        });
                    });
            });
        })
}
