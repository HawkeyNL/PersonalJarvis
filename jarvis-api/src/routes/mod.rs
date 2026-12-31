//! HTTP route handlers, grouped by concern. Each submodule owns a cohesive slice
//! of the API surface (its handlers and request DTOs); the router is still wired
//! up centrally in [`crate::build_router`]. Handlers are `pub(crate)` so the
//! router can name them while keeping them off the public crate API.

pub(crate) mod account;
pub(crate) mod agent;
pub(crate) mod agents;
pub(crate) mod app_updates;
pub(crate) mod auth;
pub(crate) mod chat;
pub(crate) mod chat_context;
pub(crate) mod coding;
pub(crate) mod copier;
pub(crate) mod crypto;
pub(crate) mod jobs;
pub(crate) mod meme;
pub(crate) mod memories;
pub(crate) mod portfolio;
pub(crate) mod roadmaps;
pub(crate) mod runs;
mod runtime_facts;
pub(crate) mod services;
pub(crate) mod system;
pub(crate) mod trading;
pub(crate) mod voice;
