//! Tenant-scoped broadcast channels, and authorisation that refuses another tenant's.
//!
//! Every tenant channel is named `tenant.{key}.{name}`, where `{key}` is the current tenant's
//! validated [`TenantKey`](crate::TenantKey): a key is `[a-z0-9_-]`, so it is always exactly one
//! segment of a channel name, and can't spell a dot or another tenant's prefix.
//!
//! - [`private`] and [`presence`] build a channel for the **current** tenant, and fail with
//!   [`TenancyError::NoTenant`] outside a tenant scope. Call them from an event's
//!   `Broadcast::broadcast_on`, which runs when the event is dispatched, so an event dispatched
//!   inside a tenant scope goes to that tenant's channels only.
//! - There is no tenant *public* channel: anyone may subscribe to a public channel without
//!   authorisation, so a key in its name would protect nothing.
//! - [`pattern`] turns a channel pattern into the tenant one for registering an authorisation
//!   handler with the framework's [`Channels`](laravel::broadcast::Channels).
//! - [`AuthorizeTenantChannels`] is middleware for the authorisation route: it refuses (`403`) a
//!   subscription to any channel that isn't the current tenant's, before the framework's
//!   handler runs.
//! - [`event()`] broadcasts through the tenant's own Reverb application, when it has one: see
//!   [`TenantReverb`].
//!
//! ```no_run
//! use laravel::broadcast::{Broadcast, Channel, Channels};
//! use laravel::event::Event;
//! use laravel::routing::{Params, Router};
//! use laravel_rust_tenancy::broadcast::{self, AuthorizeTenantChannels};
//! use laravel_rust_tenancy::middleware::InitializeTenancy;
//! use laravel_rust_tenancy::resolvers::{SubdomainResolver, find_with};
//! use laravel_rust_tenancy::{Tenant, TenantKey};
//!
//! #[derive(Clone)]
//! struct Team(String);
//!
//! impl Tenant for Team {
//!     fn tenant_key(&self) -> String { self.0.clone() }
//! }
//!
//! #[derive(Event)]
//! #[event(broadcast)]
//! pub struct OrderShipped {
//!     pub order_id: i64,
//! }
//!
//! impl Broadcast for OrderShipped {
//!     fn broadcast_on(&self) -> laravel::Result<Vec<Channel>> {
//!         // `private-tenant.acme.orders.42` when dispatched for tenant `acme`.
//!         Ok(vec![broadcast::private(&format!("orders.{}", self.order_id))?])
//!     }
//! }
//!
//! fn routes(route: &mut Router) {
//!     let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
//!     route
//!         .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams))
//!         .middleware(AuthorizeTenantChannels)
//!         .group(|route| {
//!             let mut channels = Channels::default();
//!             // `Params` holds every capture: the tenant segment (already checked) first.
//!             channels.private(
//!                 &broadcast::pattern("orders.{order}"),
//!                 |Params((_tenant, order)): Params<(String, i64)>| async move {
//!                     // Check the signed-in user may see this order.
//!                     Ok(order > 0)
//!                 },
//!             );
//!             route.post("/broadcasting/auth", channels);
//!         });
//! }
//! ```

use laravel::broadcast::Channel;
use laravel::http::{Middleware, Next, Request, Response};

use crate::{TenancyError, tenancy};

mod reverb;

pub use reverb::{PendingTenantBroadcast, TenantReverb, event, reverb};

/// The first segment of every tenant channel name.
pub const PREFIX: &str = "tenant";

/// The parameter [`pattern`] puts in the tenant segment, for the framework's channel matcher.
/// [`AuthorizeTenantChannels`] checks it before any handler runs.
pub const KEY_PARAMETER: &str = "tenant_key";

/// The current tenant's name for channel `name`: `tenant.{key}.{name}`.
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope (and the errors of
/// [`tenancy::checked_key`]), and an error when `name` is empty, has an empty segment (`a..b`),
/// or has a character a channel name can't.
///
/// ```
/// use laravel_rust_tenancy::{TenancyError, broadcast};
///
/// let error = broadcast::channel_name("orders.42").unwrap_err();
/// assert!(matches!(error.downcast_ref(), Some(TenancyError::NoTenant)));
/// ```
pub fn channel_name(name: &str) -> laravel::Result<String> {
    let key = tenancy::current_tenant_key()?.ok_or_else(|| TenancyError::NoTenant.into_error())?;
    if name.is_empty() || name.split('.').any(str::is_empty) {
        return Err(laravel::Error::msg(format!(
            "the tenant broadcast channel name `{}` must be dot-separated segments, none empty",
            name.escape_debug()
        )));
    }
    let full = format!("{PREFIX}.{}.{name}", key.as_str());
    // The framework's own check: characters and length, with the longest prefix.
    Channel::presence(full.clone())?;
    Ok(full)
}

/// A private channel for the current tenant: `private-tenant.{key}.{name}`.
///
/// # Errors
///
/// As [`channel_name`].
pub fn private(name: &str) -> laravel::Result<Channel> {
    Channel::private(channel_name(name)?)
}

/// A presence channel for the current tenant: `presence-tenant.{key}.{name}`.
///
/// # Errors
///
/// As [`channel_name`].
pub fn presence(name: &str) -> laravel::Result<Channel> {
    Channel::presence(channel_name(name)?)
}

/// The authorisation pattern for tenant channels matching `pattern`:
/// `tenant.{tenant_key}.{pattern}`. Register it with the framework's
/// [`Channels::private`](laravel::broadcast::Channels::private) or
/// [`presence`](laravel::broadcast::Channels::presence), on a route behind
/// [`AuthorizeTenantChannels`].
///
/// # Panics
///
/// When `pattern` already has a `{tenant_key}` parameter: it would capture something else.
///
/// ```
/// use laravel_rust_tenancy::broadcast;
///
/// assert_eq!(broadcast::pattern("orders.{order}"), "tenant.{tenant_key}.orders.{order}");
/// ```
#[must_use]
pub fn pattern(pattern: &str) -> String {
    assert!(
        !pattern.contains(&format!("{{{KEY_PARAMETER}}}")),
        "the tenant broadcast pattern `{pattern}` can't name `{{{KEY_PARAMETER}}}` itself"
    );
    format!("{PREFIX}.{{{KEY_PARAMETER}}}.{pattern}")
}

/// The fields of a broadcast authorisation request this middleware reads.
#[laravel::input]
struct Subscription {
    channel_name: Option<String>,
    socket_id: Option<String>,
}

/// Middleware for the broadcast authorisation route of tenant routes. Put it **after**
/// [`InitializeTenancy`](crate::middleware::InitializeTenancy).
///
/// It reads the `channel_name` the subscription asks for, as the framework's handler will, and
/// responds `403` unless it is exactly `private-tenant.{key}.…` or `presence-tenant.{key}.…` for
/// the current tenant's key, compared byte for byte. A public channel, another tenant's channel,
/// a central channel, or a request with no channel name never reaches the handler. With no
/// tenant in scope it fails closed with [`TenancyError::NoTenant`] (`500`): the middleware is in
/// the wrong place.
///
/// For a tenant with a Reverb application of its own ([`TenantReverb`]), it signs what the
/// handler allowed with that application's secret, in place of the shared one's.
#[derive(Debug, Clone, Copy, Default)]
pub struct AuthorizeTenantChannels;

impl Middleware for AuthorizeTenantChannels {
    async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
        let key =
            tenancy::current_tenant_key()?.ok_or_else(|| TenancyError::NoTenant.into_error())?;
        request.load_input().await?;
        let subscription: Subscription = request.parse()?;
        let Some(channel) = subscription
            .channel_name
            .filter(|wire| is_tenant_channel(wire, key.as_str()))
        else {
            return Err(laravel::abort(403));
        };
        let response = next.run(request).await;
        let socket = subscription.socket_id.unwrap_or_default();
        reverb::sign_as_tenant(response, &key, &socket, &channel).await
    }
}

/// Whether `wire` (a channel name with its `private-` or `presence-` prefix) is one of `key`'s
/// tenant channels, with at least one segment after the key.
fn is_tenant_channel(wire: &str, key: &str) -> bool {
    let Some(name) = wire
        .strip_prefix("private-")
        .or_else(|| wire.strip_prefix("presence-"))
    else {
        return false;
    };
    // `private-encrypted-…` isn't supported by the framework, and never a tenant channel.
    name.strip_prefix(PREFIX)
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.strip_prefix(key))
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|rest| !rest.is_empty())
}

#[cfg(test)]
mod tests {
    use super::is_tenant_channel;

    #[test]
    fn only_the_current_tenants_private_and_presence_channels_pass() {
        for wire in [
            "private-tenant.acme.orders.42",
            "presence-tenant.acme.room",
            "presence-tenant.acme.a.b.c",
        ] {
            assert!(is_tenant_channel(wire, "acme"), "{wire}");
        }
        for wire in [
            "tenant.acme.orders",
            "private-tenant.acme",
            "private-tenant.acme.",
            "private-tenant.acmex.orders",
            "private-tenant.acm.orders",
            "private-tenant.globex.orders",
            "private-tenant.ACME.orders",
            "private-Tenant.acme.orders",
            "private-tenants.acme.orders",
            "private-encrypted-tenant.acme.orders",
            "private-orders.42",
            "private-tenant..acme.orders",
            "private- tenant.acme.orders",
            "presence-tenant.acme-globex",
            "",
        ] {
            assert!(!is_tenant_channel(wire, "acme"), "{wire}");
        }
    }
}
