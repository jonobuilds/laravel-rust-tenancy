//! The `tenant` tracing span: every tenant scope runs in one carrying the key, so log lines and
//! the errors Laravel reports carry the right tenant, even while several tenants run at once in
//! one task. `tenancy::spawn` and `tenancy::stream` keep it. In both modes, on the driver
//! `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use futures_util::StreamExt as _;
use laravel::Application;
use laravel::config::Env;
use laravel::routing::Router;
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _};
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{DomainResolver, find_with};
use laravel_rust_tenancy::{Mode, TenantKey, Tenants, tenancy};
use support::{
    PREFIX, Team, database_builder_on, database_url, process_key, url_or_unreachable,
    with_database, with_database_name,
};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use tracing_core::span::Current;

// ---------------------------------------------------------------------------------------------
// A subscriber that records, for each event, its message and the `tenant` field of the nearest
// entered span that has one.
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    target: String,
    message: String,
    tenant: Option<String>,
}

struct SpanData {
    metadata: &'static Metadata<'static>,
    tenant: Option<String>,
}

#[derive(Default)]
struct Capture {
    next: AtomicU64,
    spans: Mutex<HashMap<u64, SpanData>>,
    events: Mutex<Vec<Seen>>,
}

thread_local! {
    /// The spans entered on this thread, innermost last.
    static STACK: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

#[derive(Default)]
struct Fields {
    tenant: Option<String>,
    message: Option<String>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "tenant" => self.tenant = Some(value.to_owned()),
            "message" => self.message = Some(value.to_owned()),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "tenant" => self.tenant = Some(format!("{value:?}").trim_matches('"').to_owned()),
            "message" => self.message = Some(format!("{value:?}")),
            _ => {}
        }
    }
}

impl Capture {
    fn tenant_here(&self) -> Option<String> {
        let spans = self.spans.lock().unwrap_or_else(PoisonError::into_inner);
        STACK.with(|stack| {
            stack
                .borrow()
                .iter()
                .rev()
                .find_map(|id| spans.get(id).and_then(|span| span.tenant.clone()))
        })
    }
}

impl Subscriber for Capture {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, attributes: &Attributes<'_>) -> Id {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let mut fields = Fields::default();
        attributes.record(&mut fields);
        self.spans
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                id,
                SpanData {
                    metadata: attributes.metadata(),
                    tenant: fields.tenant,
                },
            );
        Id::from_u64(id)
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
        let mut fields = Fields::default();
        values.record(&mut fields);
        if let Some(tenant) = fields.tenant
            && let Some(span) = self
                .spans
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_mut(&span.into_u64())
        {
            span.tenant = Some(tenant);
        }
    }

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let seen = Seen {
            target: event.metadata().target().to_owned(),
            message: fields.message.unwrap_or_default(),
            tenant: self.tenant_here(),
        };
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(seen);
    }

    fn enter(&self, span: &Id) {
        STACK.with(|stack| stack.borrow_mut().push(span.into_u64()));
    }

    fn exit(&self, span: &Id) {
        STACK.with(|stack| {
            let mut stack = stack.borrow_mut();
            if let Some(at) = stack.iter().rposition(|id| *id == span.into_u64()) {
                stack.remove(at);
            }
        });
    }

    fn current_span(&self) -> Current {
        let spans = self.spans.lock().unwrap_or_else(PoisonError::into_inner);
        STACK.with(|stack| match stack.borrow().last() {
            Some(id) => Current::new(Id::from_u64(*id), spans[id].metadata),
            None => Current::none(),
        })
    }
}

/// Run `body` with a fresh [`Capture`] as this thread's subscriber, and return what it saw.
async fn capture<F: Future<Output = ()>>(body: F) -> Vec<Seen> {
    let capture = Arc::new(Capture::default());
    let _default = tracing::subscriber::set_default(Arc::clone(&capture));
    body.await;
    STACK.with(|stack| stack.borrow_mut().clear());
    capture
        .events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn with_message<'a>(events: &'a [Seen], message: &str) -> Vec<&'a Seen> {
    events
        .iter()
        .filter(|seen| seen.message == message)
        .collect()
}

// ---------------------------------------------------------------------------------------------
// The application.
// ---------------------------------------------------------------------------------------------

/// What the error reporter saw: the key current while it ran.
static REPORTED: LazyLock<Mutex<Vec<Option<String>>>> = LazyLock::new(Mutex::default);

fn key(label: &str) -> String {
    format!("span{label}_{}", std::process::id())
}

async fn lookup(host: String) -> laravel::Result<Option<String>> {
    Ok(host.strip_suffix(".saas.test").map(str::to_owned))
}

async fn fail() -> laravel::Result<String> {
    Err(laravel::Error::msg("the handler failed on purpose"))
}

fn routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(InitializeTenancy::new(DomainResolver::new(lookup), teams))
        .group(|route| {
            route.get("/fail", fail);
        });
}

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("span_{label}")))
}

fn app(mode: Mode, label: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central(label)),
        move |config| {
            config.mode = mode;
            config.central_domains = vec!["saas.test".into()];
        },
    )
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_URL", "http://saas.test"),
    ]))
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
    })
    .with_errors(|errors, _config| {
        errors.report_all(|_error| {
            REPORTED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(tenancy::current_key());
        });
    })
    .with_routing(|routing, _config| {
        routing.routes(routes);
    })
    .create()
}

fn database_app() -> Application {
    app(Mode::Database, "db")
}

fn single_app() -> Application {
    app(Mode::SingleDatabase, "single")
}

/// Log `label` twice, yielding between, so tenants running at once interleave.
async fn log_twice(label: String) {
    tracing::warn!("{label}");
    tokio::task::yield_now().await;
    tracing::warn!("{label}");
}

async fn every_line_carries_its_tenant(app: &Application) {
    let (a, b, c) = (Team(key("a")), Team(key("b")), Team(key("c")));

    let events = capture(async {
        tracing::warn!("outside");
        tenancy::run(&a, async {
            tracing::warn!("inside a");
            // Central work done for a tenant is still that tenant's.
            tenancy::central(async { tracing::warn!("central inside a") }).await;
            tenancy::spawn(async { tracing::warn!("spawned from a") })
                .await
                .unwrap();
        })
        .await
        .unwrap();

        // A stream made in a's scope and polled outside it.
        let stream = tenancy::run(&a, async {
            tenancy::stream(futures_util::stream::poll_fn(|_| {
                tracing::warn!("streamed from a");
                std::task::Poll::Ready(None::<()>)
            }))
        })
        .await
        .unwrap();
        stream.collect::<Vec<()>>().await;

        // Three tenants at once, in this one task: each line carries its own.
        let (ra, rb, rc) = tokio::join!(
            tenancy::run(&a, log_twice(format!("at once {}", a.0))),
            tenancy::run(&b, log_twice(format!("at once {}", b.0))),
            tenancy::run(&c, log_twice(format!("at once {}", c.0))),
        );
        ra.unwrap();
        rb.unwrap();
        rc.unwrap();

        // An error the handler returns is reported inside the scope.
        app.get(format!("http://{}.saas.test/fail", b.0))
            .await
            .assert_status(500);
    })
    .await;

    let tenant_of = |message: &str| -> Vec<Option<String>> {
        with_message(&events, message)
            .iter()
            .map(|seen| seen.tenant.clone())
            .collect()
    };
    assert_eq!(tenant_of("outside"), [None]);
    for message in [
        "inside a",
        "central inside a",
        "spawned from a",
        "streamed from a",
    ] {
        assert_eq!(tenant_of(message), [Some(a.0.clone())], "{message}");
    }
    for team in [&a, &b, &c] {
        assert_eq!(
            tenant_of(&format!("at once {}", team.0)),
            [Some(team.0.clone()), Some(team.0.clone())]
        );
    }

    let reported: Vec<&Seen> = events
        .iter()
        .filter(|seen| seen.target == "laravel::errors")
        .collect();
    assert_eq!(reported.len(), 1, "{events:#?}");
    assert!(
        reported[0].message.contains("failed on purpose"),
        "{reported:?}"
    );
    assert_eq!(reported[0].tenant.as_deref(), Some(b.0.as_str()));
    let reported = REPORTED.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(
        reported.contains(&Some(b.0.clone())),
        "a reporter can read the tenant: {reported:?}"
    );
}

#[laravel::test(app = database_app)]
async fn the_tenant_span_in_database_per_tenant_mode(app: Application) {
    let Some(url) = database_url("the_tenant_span_in_database_per_tenant_mode") else {
        return;
    };
    with_database(&url, &central("db"), async {
        app.command("migrate").await.assert_successful();
        support::with_keys(&url, vec![key("a"), key("b"), key("c")], |_| async {
            every_line_carries_its_tenant(&app).await;
        })
        .await;
    })
    .await;
}

#[laravel::test(app = single_app)]
async fn the_tenant_span_in_single_database_mode(app: Application) {
    let Some(url) = database_url("the_tenant_span_in_single_database_mode") else {
        return;
    };
    with_database(&url, &central("single"), async {
        app.command("migrate").await.assert_successful();
        every_line_carries_its_tenant(&app).await;
    })
    .await;
}
