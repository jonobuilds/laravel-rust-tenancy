//! Tenant broadcasting end to end, against the framework's own Reverb server running as a
//! process (`tests/support/reverb_server.rs`), with WebSocket clients speaking the Pusher
//! protocol as Echo does: a tenant's browser subscribes to its own channel through the package's
//! authorisation route, can't subscribe to another tenant's, and receives only its own tenant's
//! events.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use laravel::Application;
use laravel::broadcast::{Broadcast, Channel, Channels};
use laravel::config::Env;
use laravel::config::broadcasting::Reverb;
use laravel::event::Event;
use laravel::routing::{Params, Router};
use laravel::testing::MakesHttpRequests;
use laravel_rust_tenancy::broadcast::{self, AuthorizeTenantChannels, TenantReverb};
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{SubdomainResolver, find_with};
use laravel_rust_tenancy::{
    Mode, TenancyConfig, TenancyError, TenancyServiceProvider, Tenant, TenantKey, tenancy,
};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const APP_ID: &str = "tenancy-tests";
const KEY: &str = "tenancy-key";
const SECRET: &str = "tenancy-secret";

/// The application of the tenant `initech` alone, which the server also has.
const OWN: [&str; 3] = ["tenancy-own", "tenancy-own-key", "tenancy-own-secret"];

#[derive(Clone, Debug)]
struct Team(String);

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.0.clone()
    }
}

/// Published at once, so the test needs no queue worker.
#[derive(Event)]
#[event(broadcast(immediately))]
pub struct OrderShipped {
    pub order_id: i64,
}

impl Broadcast for OrderShipped {
    fn broadcast_on(&self) -> laravel::Result<Vec<Channel>> {
        Ok(vec![broadcast::private(&format!(
            "orders.{}",
            self.order_id
        ))?])
    }
}

/// The running server: the process, which exits when its standard input (held here) closes,
/// and its address.
struct Server {
    _process: Child,
    address: String,
}

/// Build the server, and return its path.
fn build_server() -> String {
    let root = env!("CARGO_MANIFEST_DIR");
    let target = format!("{root}/target/reverb-server");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let built = Command::new(cargo)
        .current_dir(root)
        .env("CARGO_TARGET_DIR", &target)
        .args([
            "build",
            "--locked",
            "--example",
            "reverb_server",
            "--all-features",
        ])
        .status()
        .expect("cargo runs");
    assert!(built.success(), "building the Reverb server failed");
    format!("{target}/debug/examples/reverb_server")
}

/// Build the server binary and start it once for this test process. The build uses its own
/// target directory, so it never waits on the lock of the `cargo test` that runs this. CI has built
/// it already, and names it in `TENANCY_TEST_REVERB_SERVER`.
fn server() -> &'static str {
    static SERVER: OnceLock<Mutex<Server>> = OnceLock::new();
    let server = SERVER.get_or_init(|| {
        let binary = std::env::var("TENANCY_TEST_REVERB_SERVER")
            .ok()
            .filter(|path| !path.is_empty())
            .unwrap_or_else(build_server);

        // A free port, chosen here: the server's startup line is buffered when its output is a
        // pipe, so it can't be read from there.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("a free port")
            .port();
        let address = format!("127.0.0.1:{port}");
        // A clean environment: no `.env`, no inherited `REVERB_*`.
        let mut process = Command::new(binary)
            .current_dir(std::env::temp_dir())
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("APP_ENV", "testing")
            .env("REVERB_APP_ID", APP_ID)
            .env("REVERB_APP_KEY", KEY)
            .env("REVERB_APP_SECRET", SECRET)
            .args([
                "reverb:start",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("the Reverb server starts");
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while std::net::TcpStream::connect(&address).is_err() {
            if let Ok(Some(status)) = process.try_wait() {
                panic!("the Reverb server exited: {status}");
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the Reverb server didn't start listening"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        Mutex::new(Server {
            _process: process,
            address,
        })
    });
    let address = &server
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .address;
    // Leaked once per process: the address lives as long as the server.
    Box::leak(address.clone().into_boxed_str())
}

fn app() -> Application {
    let endpoint = format!("http://{}", server());
    Application::configure()
        .with_config(|config, _env| support::tenant_cache_store(config))
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(move |config, _env| {
            let mut reverb = Reverb::new(APP_ID, KEY, SECRET);
            reverb.endpoint = endpoint;
            config.broadcasting.default = "reverb".into();
            config.broadcasting.add_connection("reverb", reverb);
            let tenancy = config.section_mut::<TenancyConfig>();
            tenancy.mode = Mode::SingleDatabase;
            tenancy.central_domains = vec!["example.test".into()];
            tenancy.tenant_reverb = Some(TenantReverb::new(|key: TenantKey| async move {
                assert!(tenancy::current_key().is_none(), "it runs centrally");
                let [id, name, secret] = OWN;
                let secret = match key.as_str() {
                    "initech" => secret,
                    "wrong" => "not-the-secret",
                    "broken" => return Err(laravel::Error::msg("the lookup failed")),
                    _ => return Ok(None),
                };
                let mut reverb = Reverb::new(id, name, secret);
                reverb.endpoint = format!("http://{}", server());
                Ok(Some(reverb))
            }));
            config.queue.default = "sync".into();
        })
        .with_routing(|routing, _config| {
            routing.routes(|route: &mut Router| {
                let teams = find_with(|key: TenantKey| async move {
                    Ok(
                        matches!(key.as_str(), "acme" | "globex" | "initech" | "broken")
                            .then(|| Team(key.into())),
                    )
                });
                route
                    .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams))
                    .middleware(AuthorizeTenantChannels)
                    .group(|route| {
                        let mut channels = Channels::default();
                        channels.private(
                            &broadcast::pattern("orders.{order}"),
                            |Params((_tenant, order)): Params<(String, i64)>| async move {
                                order > 0
                            },
                        );
                        route.post("/broadcasting/auth", channels);
                    });
            });
        })
        .create()
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A browser connected to the server, with its socket ID.
struct Browser {
    socket: Socket,
    id: String,
}

impl Browser {
    async fn connect() -> Self {
        Self::connect_to(KEY).await
    }

    /// Connect to the application whose key is `key`.
    async fn connect_to(key: &str) -> Self {
        let (socket, _) =
            tokio_tungstenite::connect_async(format!("ws://{}/app/{key}?protocol=7", server()))
                .await
                .expect("connected");
        let mut browser = Self {
            socket,
            id: String::new(),
        };
        let established = browser.receive().await.expect("a handshake");
        assert_eq!(established["event"], "pusher:connection_established");
        let data: Value =
            serde_json::from_str(established["data"].as_str().expect("data")).expect("JSON");
        browser.id = data["socket_id"].as_str().expect("a socket ID").to_owned();
        browser
    }

    /// The next message that isn't a ping, or `None` after a second of silence.
    async fn receive(&mut self) -> Option<Value> {
        loop {
            let next = tokio::time::timeout(Duration::from_secs(1), self.socket.next()).await;
            let Ok(Some(Ok(Message::Text(text)))) = next else {
                return None;
            };
            let message: Value = serde_json::from_str(&text).expect("JSON");
            if message["event"] != "pusher:ping" {
                return Some(message);
            }
        }
    }

    async fn subscribe(&mut self, channel: &str, auth: &str) -> Value {
        let message = json!({
            "event": "pusher:subscribe",
            "data": { "channel": channel, "auth": auth },
        });
        self.socket
            .send(Message::Text(message.to_string().into()))
            .await
            .expect("sent");
        self.receive().await.expect("an answer")
    }
}

/// Ask the tenant's authorisation route to sign `channel` for `browser`, as Echo does.
async fn authorise(
    app: &Application,
    host: &str,
    browser: &Browser,
    channel: &str,
) -> Result<String, u16> {
    let response = app
        .post(format!("http://{host}/broadcasting/auth"))
        .form(vec![
            ("socket_id", browser.id.as_str()),
            ("channel_name", channel),
        ])
        .await;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(status);
    }
    let body: Value = serde_json::from_str(&response.text()).expect("JSON");
    Ok(body["auth"].as_str().expect("an auth signature").to_owned())
}

const ACME: &str = "private-tenant.acme.orders.1";
const GLOBEX: &str = "private-tenant.globex.orders.1";

#[laravel::test(app = app)]
async fn tenants_reach_only_their_own_channels_over_websockets(app: Application) {
    let mut acme = Browser::connect().await;
    let mut globex = Browser::connect().await;

    // Each subscribes to its own tenant's channel through its own host.
    let acme_auth = authorise(&app, "acme.example.test", &acme, ACME)
        .await
        .unwrap();
    assert_eq!(
        acme.subscribe(ACME, &acme_auth).await["event"],
        "pusher_internal:subscription_succeeded"
    );
    let globex_auth = authorise(&app, "globex.example.test", &globex, GLOBEX)
        .await
        .unwrap();
    assert_eq!(
        globex.subscribe(GLOBEX, &globex_auth).await["event"],
        "pusher_internal:subscription_succeeded"
    );

    // globex can't get acme's channel signed: not from its own host, and not from acme's host
    // for a channel the route would sign, because the signature binds acme's socket.
    assert_eq!(
        authorise(&app, "globex.example.test", &globex, ACME).await,
        Err(403)
    );
    assert_eq!(
        authorise(&app, "example.test", &globex, ACME).await,
        Err(404),
        "the central domain has no tenant to sign for"
    );
    for stolen in [acme_auth.as_str(), &format!("{KEY}:forged"), ""] {
        let answer = globex.subscribe(ACME, stolen).await;
        assert_ne!(
            answer["event"], "pusher_internal:subscription_succeeded",
            "{stolen:?} subscribed globex to acme's channel: {answer}"
        );
    }

    // An event dispatched as acme reaches acme's browser only.
    tenancy::run(&Team("acme".into()), async {
        OrderShipped { order_id: 1 }.dispatch().await
    })
    .await
    .unwrap()
    .unwrap();
    let received = acme.receive().await.expect("acme receives its event");
    assert_eq!(received["event"], "OrderShipped");
    assert_eq!(received["channel"], ACME);
    let leaked = globex.receive().await;
    assert!(leaked.is_none(), "globex received acme's event: {leaked:?}");

    // And globex's event reaches globex only.
    tenancy::run(&Team("globex".into()), async {
        OrderShipped { order_id: 1 }.dispatch().await
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        globex.receive().await.expect("globex receives its event")["channel"],
        GLOBEX
    );
    assert!(
        acme.receive().await.is_none(),
        "acme received globex's event"
    );

    // Outside a tenant scope nothing is published.
    let error = OrderShipped { order_id: 1 }.dispatch().await.unwrap_err();
    assert!(
        matches!(error.downcast_ref(), Some(TenancyError::NoTenant)),
        "{error:?}"
    );
    assert!(acme.receive().await.is_none());
    assert!(globex.receive().await.is_none());
}

/// Broadcast from a queued job, unlike [`OrderShipped`].
#[derive(Event)]
#[event(broadcast)]
pub struct OrderQueued {
    pub order_id: i64,
}

impl Broadcast for OrderQueued {
    fn broadcast_on(&self) -> laravel::Result<Vec<Channel>> {
        Ok(vec![broadcast::private(&format!(
            "orders.{}",
            self.order_id
        ))?])
    }
}

/// Not [`ACME`], whose events the other test publishes on the same server.
const ACME_2: &str = "private-tenant.acme.orders.2";
const INITECH: &str = "private-tenant.initech.orders.1";

/// A tenant with a Reverb application of its own: its browsers connect to it, its subscriptions
/// are signed for it, and its events go through it and not through the shared one.
#[laravel::test(app = app)]
async fn a_tenant_can_have_its_own_reverb_application(app: Application) {
    let as_tenant = |key: &str| Team(key.to_owned());
    let key = tenancy::run(&as_tenant("initech"), broadcast::reverb())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(key.unwrap().key, OWN[1]);
    let shared = tenancy::run(&as_tenant("acme"), broadcast::reverb())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(shared.unwrap().key, KEY);
    assert!(broadcast::reverb().await.is_err(), "no tenant");

    let mut own = Browser::connect_to(OWN[1]).await;
    let mut acme = Browser::connect().await;
    let auth = authorise(&app, "initech.example.test", &own, INITECH)
        .await
        .unwrap();
    assert!(auth.starts_with(&format!("{}:", OWN[1])), "{auth}");
    assert_eq!(
        own.subscribe(INITECH, &auth).await["event"],
        "pusher_internal:subscription_succeeded"
    );
    // The signature is no use on the shared application.
    assert_ne!(
        acme.subscribe(INITECH, &auth).await["event"],
        "pusher_internal:subscription_succeeded"
    );
    // Refused as ever, and a failed lookup never signs for the shared application.
    assert_eq!(
        authorise(&app, "initech.example.test", &own, ACME).await,
        Err(403)
    );
    let broken = "private-tenant.broken.orders.1";
    assert_eq!(
        authorise(&app, "broken.example.test", &acme, broken).await,
        Err(500)
    );

    // From a job and at once; the shared application never hears of either.
    let auth = authorise(&app, "acme.example.test", &acme, ACME_2)
        .await
        .unwrap();
    acme.subscribe(ACME_2, &auth).await;
    Box::pin(tenancy::run(&as_tenant("initech"), async {
        broadcast::event(OrderQueued { order_id: 1 }).await.unwrap();
        broadcast::event(OrderShipped { order_id: 1 })
            .immediately()
            .await
            .unwrap();
    }))
    .await
    .unwrap();
    for name in ["OrderQueued", "OrderShipped"] {
        let received = own.receive().await.expect("its own event");
        assert_eq!(received["event"], name);
        assert_eq!(received["channel"], INITECH);
        assert_eq!(received["data"], r#"{"order_id":1}"#);
    }
    assert_eq!(acme.receive().await, None);

    // A tenant with none of its own: through the shared one.
    Box::pin(tenancy::run(&as_tenant("acme"), async {
        broadcast::event(OrderShipped { order_id: 2 }).await
    }))
    .await
    .unwrap()
    .unwrap();
    assert_eq!(acme.receive().await.expect("its event")["channel"], ACME_2);
    assert!(own.receive().await.is_none());

    // Credentials Reverb refuses, and a lookup that fails: errors, with no secret in them, and
    // nothing sent through the shared application.
    for key in ["wrong", "broken"] {
        let error = Box::pin(tenancy::run(&as_tenant(key), async {
            broadcast::event(OrderShipped { order_id: 1 })
                .immediately()
                .await
        }))
        .await
        .unwrap()
        .unwrap_err();
        let said = format!("{error:?}");
        assert!(!said.contains("not-the-secret"), "{said}");
        assert!(!said.contains("auth_signature"), "{said}");
    }
    assert!(
        broadcast::event(OrderShipped { order_id: 1 })
            .await
            .is_err()
    );
}
