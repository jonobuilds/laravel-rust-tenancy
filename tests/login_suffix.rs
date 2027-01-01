//! `postgres_login_suffix`: tenants' connections log in through a proxy that routes each login by
//! the end of its user name, as `PlanetScale`'s does, while their roles keep their own names. The
//! proxy here is a few lines: it refuses a login without the suffix and takes it off the others.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::io::{Read as _, Write as _};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::LazyLock;

use laravel::Application;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{TenantKey, Tenants, tenancy};

use support::{PREFIX, Team, TestDriver, driver, process_key, with_database_name};

const SUFFIX: &str = ".br_abc123";
const ROLE_PREFIX: &str = "tenancy_test_x";

/// The server behind the proxy, when this driver has one.
fn server() -> Option<String> {
    let url = std::env::var("TENANCY_TEST_ROLES_URL").ok()?;
    (driver() == TestDriver::Postgres && !url.is_empty()).then_some(url)
}

/// The proxy's port. Its threads end with the test process.
static PROXY: LazyLock<u16> = LazyLock::new(|| {
    let server = url::Url::parse(&server().unwrap()).unwrap();
    let to = (
        server.host_str().unwrap().to_owned(),
        server.port().unwrap_or(5432),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let to = to.clone();
            std::thread::spawn(move || {
                let _ = serve(client, &to);
            });
        }
    });
    port
});

/// One message of a client's start-up: its length, then the rest.
fn start_up(client: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut length = [0; 4];
    client.read_exact(&mut length)?;
    let mut body = vec![0; u32::from_be_bytes(length) as usize - 4];
    client.read_exact(&mut body)?;
    Ok(body)
}

fn serve(mut client: TcpStream, to: &(String, u16)) -> std::io::Result<()> {
    let mut body = start_up(&mut client)?;
    while body.starts_with(&80_877_103_u32.to_be_bytes()) {
        // SSLRequest: no.
        client.write_all(b"N")?;
        body = start_up(&mut client)?;
    }
    // The protocol, then `name\0value\0` pairs.
    let (protocol, pairs) = body.split_at(4);
    let mut fields: Vec<Vec<u8>> = pairs.split(|b| *b == 0).map(<[u8]>::to_vec).collect();
    let user = fields.iter().step_by(2).position(|name| name == b"user");
    let user = &mut fields[user.expect("a user") * 2 + 1];
    let Some(name) = user.strip_suffix(SUFFIX.as_bytes()) else {
        let mut text = b"SFATAL\0C28000\0Mno route for this user\0\0".to_vec();
        let mut error = vec![b'E'];
        error.extend(u32::try_from(text.len() + 4).unwrap().to_be_bytes());
        error.append(&mut text);
        return client.write_all(&error);
    };
    *user = name.to_vec();
    let pairs = fields.join(&0);
    let mut server = TcpStream::connect(to)?;
    server.write_all(&u32::try_from(pairs.len() + 8).unwrap().to_be_bytes())?;
    server.write_all(protocol)?;
    server.write_all(&pairs)?;
    let (mut from_client, mut to_server) = (client.try_clone()?, server.try_clone()?);
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut from_client, &mut to_server);
        let _ = to_server.shutdown(Shutdown::Both);
    });
    std::io::copy(&mut server, &mut client)?;
    client.shutdown(Shutdown::Both)
}

/// The server's URL through the proxy, as the same account.
fn proxied() -> String {
    let mut url = url::Url::parse(&server().unwrap()).unwrap();
    let user = format!("{}{SUFFIX}", url.username());
    url.set_username(&user).unwrap();
    url.set_host(Some("127.0.0.1")).unwrap();
    url.set_port(Some(*PROXY)).unwrap();
    url.to_string()
}

fn central() -> String {
    format!("{PREFIX}{}", process_key("sfx_central"))
}

fn app() -> Application {
    let on = server().is_some();
    let url = if on {
        proxied()
    } else {
        support::unreachable_url()
    };
    support::database_builder_on(&url, &with_database_name(&url, &central()), move |config| {
        config.tenant_database_users = on;
        config.tenant_user_prefix = ROLE_PREFIX.into();
        if on {
            config.postgres_login_suffix = SUFFIX.into();
        }
    })
    .replace_env(laravel::config::Env::from_iter([
        ("APP_ENV", "testing"),
        (
            "APP_KEY",
            "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        ),
    ]))
    .with_migrations(laravel_rust_tenancy::tenant_users::migrations())
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
        app.instance(TenantMigrations::new());
    })
    .create()
}

#[laravel::test(app = app)]
async fn tenants_log_in_through_a_proxy_that_routes_by_user_name(app: Application) {
    let Some(url) = server() else {
        return;
    };
    support::with_database(&url, &central(), async {
        app.command("migrate").await.assert_successful();
        let key = process_key("sfx");
        support::with_cleanup(&url, std::slice::from_ref(&key), async {
            let team = Team(key.clone());
            let tenants = laravel::resolve::<Tenants>().await.unwrap();
            tenants.provision(&team).await.unwrap();

            let who = || async {
                Box::pin(tenancy::run(&team, async {
                    support::scalar("SELECT session_user::text").await
                }))
                .await
                .unwrap()
            };
            // The role has its own name on the server. The proxy lets no login in without the
            // suffix, so the connection logged in with it.
            let role = who().await;
            assert!(
                role.starts_with(ROLE_PREFIX) && !role.contains(SUFFIX),
                "{role}"
            );

            // A new password is set, and logged in with, through the same route.
            app.command(&format!("tenants:db-users --rotate --tenant={key}"))
                .await
                .assert_successful();
            assert_ne!(who().await, role);

            tenants.deprovision(&team).await.unwrap();
        })
        .await;
    })
    .await;
}

/// Boot refuses a suffix the template's own user doesn't have.
#[test]
fn a_template_on_another_route_is_refused() {
    if driver() != TestDriver::Postgres {
        return;
    }
    let app = support::database_builder(&support::unreachable_url(), |config| {
        config.tenant_database_users = true;
        config.postgres_login_suffix = SUFFIX.into();
    })
    .create();
    let error = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(app.boot())
        .unwrap_err();
    assert!(
        error.to_string().contains("postgres_login_suffix"),
        "{error}"
    );
}
