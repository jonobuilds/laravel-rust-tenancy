//! An example multi-tenant application: each team has its own PostgreSQL database.

mod app;
pub mod commands;
pub mod events;
pub mod handlers;
pub mod models;
pub mod tenants;

pub use app::configure;
