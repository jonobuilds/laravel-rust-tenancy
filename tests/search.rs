//! Search inside a tenant's scope: the `database` engine searches the tenant's own database, and
//! `TenantIndexes` keeps an index per tenant on another engine. On the driver
//! `TENANCY_TEST_DRIVER` selects.

#![cfg(feature = "search")]
// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex, PoisonError};

use laravel::Application;
use laravel::config::search::{EngineConfig, Search as Settings};
use laravel::model::{create, model};
use laravel::search::{Document, Engine, Hits, Index, Search, Searchable};
use laravel_rust_tenancy::search::TenantIndexes;
use laravel_rust_tenancy::tenancy;
use serde_json::Value as Json;
use support::{Team, process_key, url_or_unreachable};

#[model(searchable, table = "notes")]
struct Note {
    id: i64,
    #[search]
    body: String,
}

impl Searchable for Note {}

/// Each index's keys, by the index's name.
static INDEXES: LazyLock<Mutex<BTreeMap<String, Vec<Json>>>> = LazyLock::new(Mutex::default);

struct Recorder;

impl Engine for Recorder {
    async fn upsert(&self, index: &Index, documents: &[Document]) -> laravel::Result<()> {
        INDEXES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(index.name.clone())
            .or_default()
            .extend(documents.iter().map(|document| document.key.clone()));
        Ok(())
    }

    async fn delete(&self, _: &Index, _: &[Json]) -> laravel::Result<()> {
        Ok(())
    }

    async fn search(&self, index: &Index, _: &Search) -> laravel::Result<Hits> {
        let keys = INDEXES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&index.name)
            .cloned()
            .unwrap_or_default();
        let total = keys.len() as u64;
        Ok(Hits::new(keys, total))
    }

    async fn flush(&self, _: &Index) -> laravel::Result<()> {
        Ok(())
    }

    async fn sync_index(&self, _: &Index) -> laravel::Result<()> {
        Ok(())
    }

    async fn delete_index(&self, _: &str) -> laravel::Result<bool> {
        Ok(false)
    }
}

fn app() -> Application {
    support::database_builder(&url_or_unreachable(), |_| {}).create()
}

fn own_engine() -> Application {
    support::database_builder(&url_or_unreachable(), |_| {})
        .with_config(|config, _| {
            config.set(Settings {
                engine: EngineConfig::custom("recorder").into(),
                ..Settings::default()
            });
        })
        .with_services(|app| {
            app.search().extend("recorder", |_app, _definition| async {
                Ok(TenantIndexes::new(Recorder))
            });
        })
        .create()
}

/// Write one note in each of two tenants, then search both.
async fn search_two(label: &str) -> Option<Vec<Team>> {
    let url = support::database_url("search")?;
    let keys = vec![
        process_key(&format!("{label}_a")),
        process_key(&format!("{label}_b")),
    ];
    let mut found = Vec::new();
    support::with_keys(&url, keys, |teams| async {
        for team in &teams {
            let body = format!("rocket of {}", team.0);
            Box::pin(tenancy::run(team, async move {
                support::execute(
                    "CREATE TABLE notes (id BIGINT PRIMARY KEY, body VARCHAR(190) NOT NULL)",
                )
                .await;
                create!(Note { id: 1, body: body }).await
            }))
            .await
            .unwrap()
            .unwrap();
        }
        for team in &teams {
            let notes = Box::pin(tenancy::run(team, async {
                Note::search("rocket").get().await
            }))
            .await
            .unwrap()
            .unwrap();
            let bodies: Vec<_> = notes.iter().map(|note| note.body.clone()).collect();
            assert_eq!(bodies, [format!("rocket of {}", team.0)]);
        }
        found = teams;
    })
    .await;
    Some(found)
}

#[laravel::test(app = app)]
async fn the_database_engine_searches_the_tenants_own_database(_app: Application) {
    search_two("find").await;
}

#[laravel::test(app = own_engine)]
async fn each_tenant_has_its_own_index_on_another_engine(_app: Application) {
    let Some(teams) = search_two("index").await else {
        return;
    };
    let names: Vec<_> = INDEXES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .keys()
        .cloned()
        .collect();
    let expected: Vec<_> = teams
        .iter()
        .map(|team| format!("t{}_{}_notes", team.0.len(), team.0))
        .collect();
    assert_eq!(names, expected);
}
