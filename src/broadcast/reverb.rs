//! Broadcasting through a tenant's own Reverb application.
//!
//! The framework publishes and signs with the credentials of a connection in its configuration,
//! which every tenant shares and which can't change while the application runs. So the package
//! publishes a tenant's events itself, over Reverb's HTTP API, and signs its subscriptions.

use std::fmt::Write as _;
use std::future::IntoFuture;
use std::pin::Pin;

use laravel::axum::body::{Body, to_bytes};
use laravel::broadcast::{Broadcast, ChannelKind};
use laravel::config::broadcasting::{Broadcasting, ConnectionConfig, Reverb};
use laravel::context::Context;
use laravel::http::{Response, StatusCode};
use laravel::queue::{Attempt, job};
use laravel::time::SignedDuration;
use laravel_workflow::context::Internals as _;
use laravel_workflow::crypt::hmac;
use md5::{Digest as _, Md5};
use serde::Serialize;

use crate::config::with_config;
use crate::lookup::Lookup;
use crate::{TenancyError, TenantKey, tenancy};

/// Finds the Reverb application of a tenant that has one of its own, by the tenant's key:
/// [`TenancyConfig::tenant_reverb`](crate::TenancyConfig::tenant_reverb).
///
/// `None` is a tenant that uses the application's own connection. The function runs centrally, so
/// it can read the tenant's row, and is called each time, so a changed secret is used at once.
///
/// ```no_run
/// use laravel::Application;
/// use laravel::config::broadcasting::Reverb;
/// use laravel_rust_tenancy::broadcast::TenantReverb;
/// use laravel_rust_tenancy::{TenancyConfig, TenantKey};
///
/// # struct Credentials { id: String, key: String, secret: String }
/// # async fn credentials_of(_: &TenantKey) -> laravel::Result<Option<Credentials>> { Ok(None) }
/// async fn reverb_of(key: TenantKey) -> laravel::Result<Option<Reverb>> {
///     // From the tenant's row, with the secret decrypted:
///     Ok(credentials_of(&key).await?.map(|own| {
///         Reverb::new(own.id, own.key, own.secret).endpoint("https://ws.example.com")
///     }))
/// }
///
/// let app = Application::configure()
///     .with_config(|config, _env| {
///         config.section_mut::<TenancyConfig>().tenant_reverb = Some(TenantReverb::new(reverb_of));
///     })
///     .create();
/// ```
///
/// It's used while the default broadcast connection is a Reverb one. With `log` or `discard`, as in
/// development and tests, no tenant's own application is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantReverb(Lookup<Reverb>);

impl TenantReverb {
    /// Find tenants' applications with `find`.
    pub fn new<F, Fut>(find: F) -> Self
    where
        F: Fn(TenantKey) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = laravel::Result<Option<Reverb>>> + Send + 'static,
    {
        Self(Lookup::new(find))
    }
}

/// The default connection's Reverb application, or `None` when it isn't a Reverb connection.
fn shared() -> laravel::Result<Option<Reverb>> {
    checked(&laravel::config().broadcasting)
}

/// The Reverb application of `broadcasting`'s default connection, as the framework checks it.
fn checked(broadcasting: &Broadcasting) -> laravel::Result<Option<Reverb>> {
    match laravel_workflow::broadcast::connection(broadcasting, &broadcasting.default) {
        Ok(ConnectionConfig::Reverb(reverb)) => Ok(Some(reverb.clone())),
        Ok(_) => Ok(None),
        Err(reason) => Err(laravel::Error::msg(reason)),
    }
}

/// `key`'s own Reverb application, if it has one and broadcasting goes to Reverb at all.
async fn own(key: &TenantKey) -> laravel::Result<Option<Reverb>> {
    let Some(lookup) = with_config(|config| config.tenant_reverb.clone())? else {
        return Ok(None);
    };
    if shared()?.is_none() {
        return Ok(None);
    }
    let Some(own) = lookup.0.find(key).await? else {
        return Ok(None);
    };
    let mut broadcasting = Broadcasting::default();
    broadcasting.add_connection("tenant", own);
    broadcasting.default = "tenant".into();
    checked(&broadcasting)
        .map_err(|error| error.context(format!("tenant `{key}`'s own Reverb application")))
}

/// The Reverb application the current tenant's browsers connect to: its own, or the default
/// connection's. `None` when broadcasting doesn't go to Reverb. Give a page its `key`, and never its
/// `secret`.
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, the error of the function in
/// [`TenantReverb`], and an error for credentials Reverb can't have.
pub async fn reverb() -> laravel::Result<Option<Reverb>> {
    let key = tenancy::current_tenant_key()?.ok_or_else(|| TenancyError::NoTenant.into_error())?;
    match own(&key).await? {
        Some(own) => Ok(Some(own)),
        None => shared(),
    }
}

/// Dispatch `event` as `laravel::broadcast::event` does, and broadcast it through the current
/// tenant's own Reverb application if it has one ([`TenantReverb`]).
///
/// The event's listeners run either way. For a tenant with no application of its own, this is
/// `laravel::broadcast::event(event)`. Otherwise the broadcast is queued on the connection and queue
/// that broadcasts use, whatever the event's attribute says, unless
/// [`immediately`](PendingTenantBroadcast::immediately) is called. The queued job holds the tenant's
/// key and never its credentials.
///
/// `event.dispatch()` always uses the shared application, which such a tenant's browsers aren't
/// connected to.
///
/// ```no_run
/// # use laravel::broadcast::{Broadcast, Channel};
/// # #[derive(laravel::event::Event)]
/// # #[event(broadcast)]
/// # struct OrderShipped { order_id: i64 }
/// # impl Broadcast for OrderShipped {
/// #     fn broadcast_on(&self) -> laravel::Result<Vec<Channel>> { Ok(Vec::new()) }
/// # }
/// use laravel_rust_tenancy::broadcast;
///
/// # async fn example() -> laravel::Result<()> {
/// // Inside a tenant scope:
/// broadcast::event(OrderShipped { order_id: 42 }).await?;
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// When awaited: [`TenancyError::NoTenant`] outside a tenant scope, as [`reverb`], and as the
/// framework's.
pub const fn event<E: Broadcast>(event: E) -> PendingTenantBroadcast<E> {
    PendingTenantBroadcast {
        event,
        others: false,
        immediately: false,
    }
}

/// An event to broadcast as the current tenant, once awaited: see [`event()`].
#[derive(Debug)]
#[must_use = "a broadcast event is dispatched only when awaited"]
pub struct PendingTenantBroadcast<E> {
    event: E,
    others: bool,
    immediately: bool,
}

impl<E: Broadcast> PendingTenantBroadcast<E> {
    /// Leave out the browser that made the request, which its `X-Socket-ID` header names.
    pub const fn to_others(mut self) -> Self {
        self.others = true;
        self
    }

    /// Publish to the tenant's own application before returning, rather than from a queued job.
    /// It changes nothing for a tenant without one: the event's attribute decides.
    pub const fn immediately(mut self) -> Self {
        self.immediately = true;
        self
    }

    async fn send(self) -> laravel::Result<()> {
        let key =
            tenancy::current_tenant_key()?.ok_or_else(|| TenancyError::NoTenant.into_error())?;
        let own = own(&key).await?;
        let broadcast = match &own {
            Some(_) => self.prepare(&key)?,
            None => None,
        };
        let mut pending = laravel::broadcast::event(self.event);
        if self.others {
            pending = pending.to_others();
        }
        let (Some(own), Some(broadcast)) = (own, broadcast) else {
            return pending.await;
        };

        // The framework checks the event and runs its listeners, and broadcasts it nowhere.
        pending.via(discarding()?).await?;
        if self.immediately {
            // As the framework's own: never for data that rolled back.
            return laravel_workflow::queue::after_commit(move || async move {
                publish(&own, &broadcast).await.map_err(Refused::into_error)
            })
            .await;
        }
        let config = laravel::config();
        let mut dispatch = broadcast.dispatch();
        if let Some(connection) = &config.broadcasting.queue_connection {
            dispatch = dispatch.on_connection(connection);
        }
        if let Some(queue) = &config.broadcasting.queue {
            dispatch = dispatch.on_queue(queue);
        }
        dispatch.await?;
        Ok(())
    }

    /// What to publish for the event, or `None` when it has nothing to broadcast.
    fn prepare(&self, key: &TenantKey) -> laravel::Result<Option<BroadcastAsTenant>> {
        if !self.event.broadcast_when() {
            return Ok(None);
        }
        let channels = self.event.broadcast_on()?;
        if channels.is_empty() {
            return Ok(None);
        }
        let socket = if self.others {
            Context::current()
                .as_ref()
                .and_then(|context| context.request())
                .and_then(|request| request.broadcast_socket())
                .map(str::to_owned)
        } else {
            None
        };
        Ok(Some(BroadcastAsTenant {
            tenant: key.to_string(),
            name: self.event.broadcast_as().to_owned(),
            channels: channels
                .iter()
                .map(|channel| {
                    let prefix = match channel.kind() {
                        ChannelKind::Public => "",
                        ChannelKind::Private => "private-",
                        ChannelKind::Presence => "presence-",
                    };
                    format!("{prefix}{}", channel.name())
                })
                .collect(),
            data: self.event.broadcast_with()?.to_string(),
            socket,
        }))
    }
}

impl<E: Broadcast> IntoFuture for PendingTenantBroadcast<E> {
    type Output = laravel::Result<()>;
    type IntoFuture = Pin<Box<dyn Future<Output = laravel::Result<()>> + Send>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

/// The name of a broadcast connection that broadcasts nowhere. The framework's defaults have one.
fn discarding() -> laravel::Result<String> {
    laravel::config()
        .broadcasting
        .connections
        .iter()
        .find(|(_, connection)| matches!(connection, ConnectionConfig::Discard))
        .map(|(name, _)| name.clone())
        .ok_or_else(|| {
            laravel::Error::msg(
                "a tenant with its own Reverb application needs a `discard` broadcast connection, \
                 which the framework's defaults have: add `ConnectionConfig::Discard` back to \
                 `config.broadcasting.connections`",
            )
        })
}

/// A queued broadcast through a tenant's own Reverb application, which is looked up again when it
/// runs.
#[derive(laravel::queue::Queueable)]
struct BroadcastAsTenant {
    tenant: String,
    name: String,
    channels: Vec<String>,
    data: String,
    socket: Option<String>,
}

// As the framework's own job for a broadcast.
#[job(name = "tenancy.broadcast", tries = 3, backoff = [SignedDuration::from_secs(1), SignedDuration::from_secs(5)])]
impl BroadcastAsTenant {
    async fn handle(self, attempt: &Attempt) -> laravel::Result<()> {
        let key = TenantKey::parse(&self.tenant)?;
        // Without one of its own since, its browsers now connect to the shared one.
        let reverb = match own(&key).await? {
            Some(own) => own,
            None => match shared()? {
                Some(shared) => shared,
                None => return Ok(()),
            },
        };
        match publish(&reverb, &self).await {
            Ok(()) => Ok(()),
            Err(refused) if refused.for_good => {
                attempt.fail(refused.into_error());
                Ok(())
            }
            Err(refused) => Err(refused.into_error()),
        }
    }
}

/// Why Reverb didn't take a broadcast, without the request, whose URL is signed.
struct Refused {
    error: laravel::Error,
    /// Reverb would refuse it again.
    for_good: bool,
}

impl Refused {
    fn into_error(self) -> laravel::Error {
        self.error
    }
}

impl<E: Into<laravel::Error>> From<E> for Refused {
    fn from(error: E) -> Self {
        Self {
            error: error.into(),
            for_good: false,
        }
    }
}

/// The body of Reverb's `POST /apps/{id}/events`.
#[derive(Serialize)]
struct Published<'a> {
    name: &'a str,
    channels: &'a [String],
    data: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    socket_id: Option<&'a str>,
}

/// Publish `broadcast` to `reverb`, a hundred channels at a time, which is the most it takes.
async fn publish(reverb: &Reverb, broadcast: &BroadcastAsTenant) -> Result<(), Refused> {
    let path = format!("/apps/{}/events", reverb.app_id);
    let url = format!("{}{path}", reverb.endpoint.trim_end_matches('/'));
    for channels in broadcast.channels.chunks(100) {
        let body = serde_json::to_vec(&Published {
            name: &broadcast.name,
            channels,
            data: &broadcast.data,
            socket_id: broadcast.socket.as_deref(),
        })
        .map_err(laravel::Error::from)?;
        let query = signed_query(reverb, &path, &body, laravel::now().timestamp().as_second());
        let response = laravel::http::client::post(&url)
            .query(query)
            .redact_url()
            .body(body, "application/json")
            .timeout(*reverb.timeout)
            .send()
            .await
            .map_err(|error| {
                laravel::Error::from(error).context("couldn't send the broadcast to Reverb")
            })?;
        if !response.successful() {
            let status = response.status();
            return Err(Refused {
                error: laravel::Error::msg(format!(
                    "tenant `{}`'s Reverb application refused the broadcast with HTTP {}",
                    broadcast.tenant,
                    status.as_u16()
                )),
                for_good: status.is_client_error()
                    && status != StatusCode::REQUEST_TIMEOUT
                    && status != StatusCode::TOO_MANY_REQUESTS,
            });
        }
    }
    Ok(())
}

/// The query that proves the request is the application's: the Pusher protocol's.
fn signed_query(
    reverb: &Reverb,
    path: &str,
    body: &[u8],
    timestamp: i64,
) -> [(&'static str, String); 5] {
    let mut md5 = String::with_capacity(32);
    for byte in Md5::digest(body) {
        let _ = write!(md5, "{byte:02x}");
    }
    let signature = hmac::sign(
        reverb.secret.as_bytes(),
        [format!(
            "POST\n{path}\nauth_key={}&auth_timestamp={timestamp}&auth_version=1.0&body_md5={md5}",
            reverb.key
        )],
    );
    [
        ("auth_key", reverb.key.clone()),
        ("auth_timestamp", timestamp.to_string()),
        ("auth_version", "1.0".into()),
        ("body_md5", md5),
        ("auth_signature", signature),
    ]
}

/// The most of an authorisation's response to read: a presence member's details are in it.
const MOST: usize = 1024 * 1024;

/// `response`, the framework's answer to a subscription, signed for `key`'s own application if it
/// has one. A refusal is left as it is.
pub(super) async fn sign_as_tenant(
    response: Response,
    key: &TenantKey,
    socket: &str,
    channel: &str,
) -> laravel::Result<Response> {
    if response.status() != StatusCode::OK {
        return Ok(response);
    }
    let Some(own) = own(key).await? else {
        return Ok(response);
    };
    let (mut parts, body) = response.into_http().into_parts();
    let granted: serde_json::Value = serde_json::from_slice(&to_bytes(body, MOST).await?)?;
    if granted.get("auth").is_none() {
        return Err(laravel::Error::msg(
            "`AuthorizeTenantChannels` expects the framework's `Channels` to answer the route",
        ));
    }
    let member = granted
        .get("channel_data")
        .and_then(|data| data.as_str())
        .map(str::to_owned);
    let signed = laravel_workflow::broadcast::grant(&own, socket, channel, member);
    parts.headers.remove("content-length");
    Ok(Response::from_http(
        laravel::axum::http::Response::from_parts(parts, Body::from(signed.to_string())),
    ))
}

#[cfg(test)]
mod tests {
    use super::{Reverb, signed_query};

    /// The worked example in Pusher's HTTP API reference.
    #[test]
    fn a_request_is_signed_as_the_protocol_says() {
        let reverb = Reverb::new("3", "278d425bdf160c739803", "7ad3773142a6692b25b8");
        let body = br#"{"name":"foo","channels":["project-3"],"data":"{\"some\":\"data\"}"}"#;
        let query = signed_query(&reverb, "/apps/3/events", body, 1_353_088_179);
        assert_eq!(query[3].1, "ec365a775a4cd0599faeb73354201b6f");
        assert_eq!(
            query[4].1,
            "da454824c97ba181a32ccc17a72625ba02771f50b50e1e7430e47a1f3f457e6c"
        );
    }
}
