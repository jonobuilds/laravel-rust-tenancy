# Broadcasting

## Introduction

Laravel Rust broadcasts events to channels on a Reverb server, and authorises subscriptions to private and presence channels at an HTTP route (see the framework's broadcasting guide). The package adds **tenant channels**, so an event dispatched for `acme` reaches `acme`'s users only.

Every tenant channel is named `tenant.{key}.{name}`, built from the current tenant's validated key. The authorisation route refuses a subscription to any channel that isn't the current tenant's before your handler runs. It works in both modes and on every driver: nothing here touches a database.

## Broadcasting on a tenant's channels {#broadcast-on-the-tenant-s-channels}

Build the event's channels with `broadcast::private(name)` or `broadcast::presence(name)`, in its `Broadcast::broadcast_on`:

```rust no_run
use laravel::broadcast::{Broadcast, Channel};
use laravel::event::Event;
use laravel_rust_tenancy::broadcast;

/// A project changed, for everyone in the tenant watching it.
#[derive(Event)]
#[event(broadcast)]
pub struct ProjectUpdated {
    /// The project.
    pub project_id: i64,
}

impl Broadcast for ProjectUpdated {
    fn broadcast_on(&self) -> laravel::Result<Vec<Channel>> {
        // `private-tenant.acme.projects.42` when dispatched for tenant `acme`.
        Ok(vec![broadcast::private(&format!("projects.{}", self.project_id))?])
    }
}
```

The framework runs `broadcast_on` when the event is dispatched, so an event dispatched inside a tenant scope (a request, a tenant job) goes to that tenant's channels only.

Outside a tenant scope, and inside `tenancy::central`, the helpers fail with `NoTenant`, so central code can't broadcast to a tenant's channel by accident.

Use the `Broadcast` trait, not the `#[event(broadcast(private = "…"))]` attribute: the attribute builds the name from the event's fields, which can name any tenant. For a one-off `laravel::broadcast::private(..)` broadcast, `broadcast::channel_name(name)` returns the bare name.

**There are no tenant public channels.** Anyone may subscribe to a public channel without asking your application, so a key in its name would protect nothing. Use a private channel for anything only a tenant's users may see.

## Authorising subscriptions {#authorise-subscriptions}

Echo asks your application whether the signed-in user may join a private or presence channel. For tenant channels, route the framework's `Channels` as an ordinary `POST` handler in your tenant routes, behind `InitializeTenancy` and then `AuthorizeTenantChannels`, and register patterns with `broadcast::pattern`:

```rust no_run
use laravel::broadcast::Channels;
use laravel::routing::{Params, Router};
use laravel_rust_tenancy::broadcast::{self, AuthorizeTenantChannels};
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{SubdomainResolver, find_with};
use laravel_rust_tenancy::{Tenant, TenantKey};

#[derive(Clone)]
struct Team(String);

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.0.clone()
    }
}

fn routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams))
        .middleware(AuthorizeTenantChannels)
        .group(|route| {
            let mut channels = Channels::default();
            // `tenant.{tenant_key}.projects.{project}`. `Params` holds every capture, the tenant
            // segment first; the middleware has already checked it is the current tenant's.
            channels.private(
                &broadcast::pattern("projects.{project}"),
                |Params((_tenant, project)): Params<(String, i64)>| async move {
                    // Check the signed-in user may see this project.
                    Ok(project > 0)
                },
            );
            route.post("/tenant/broadcasting/auth", channels);
        });
}
```

`AuthorizeTenantChannels` responds `403` unless the subscription is for `private-tenant.{key}.…` or `presence-tenant.{key}.…`, for the current tenant. Another tenant's channel, a central channel, a public channel, an encrypted channel and a request with no channel name never reach your handler.

Your handler still decides whether **the user** may join. The middleware only guarantees the channel belongs to the tenant the request is for.

The framework's `routing.channels(..)` registers `POST /broadcasting/auth` in the `web` group, for central channels. Give the tenant route its own path, as above, and point Echo's `authEndpoint` at it on tenant pages.

### When authorisation fails {#when-authorisation-fails}

- **With no tenant in scope**, the middleware fails closed with `NoTenant` (`500`). It's before `InitializeTenancy`, or on a central route.
- **A tenant that isn't ready, or is in maintenance,** is refused by `InitializeTenancy` first (`503`).

## What the package doesn't check {#what-it-doesn-t-cover}

- **A channel named by hand** (`Channel::private(format!("tenant.{other}.x"))`) isn't checked when it's broadcast on: the helpers are how tenant code names channels. Subscriptions to it are still refused for every tenant but `other`.
- **Client events** (`whisper`) go from browser to browser through Reverb without reaching your application, on channels the browser was authorised for.

## Under the hood

### Channel names {#channel-names}

A key is `[a-z0-9_-]`, so it is always exactly one segment of a channel name: it can't contain a dot, and no key is a prefix of another's segment. `AuthorizeTenantChannels` reads the `channel_name` the subscription asks for, exactly as the framework's handler will, and compares it with the current tenant's prefix byte for byte. The `Params` your handler receives hold every capture of the pattern, the tenant segment first.

### Tests {#tests}

The tests check names, dispatch and authorisation with the framework's broadcast fake and HTTP test client. They also run end to end against the framework's own Reverb server: WebSocket clients for two tenants subscribe through the authorisation route, a stolen or forged signature is refused, and each receives only its own tenant's events. The server is a test-only dependency: an application using the package never compiles it.
