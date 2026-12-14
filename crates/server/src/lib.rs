//! hiver-server library: logic lives here so integration tests can use it.

pub mod ai;
pub mod ai_hub;
pub mod app;
pub mod audit;
pub mod auth;
pub mod blobs;
pub mod config;
pub mod crypto;
pub mod error;
pub mod extract;
pub mod landing;
pub mod maintenance;
pub mod osrun;
pub mod queue;
pub mod registry;
pub mod routes;
pub mod schedule;
pub mod ssrf;
pub mod ui;
pub mod webhook;
pub mod webhook_http;

#[cfg(feature = "testing")]
pub mod testing;
