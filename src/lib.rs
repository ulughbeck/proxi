//! A small API gateway with independent provider and wire-format boundaries.
//!
//! HTTP endpoints in `gateway::http` and Responses connections in `gateway::websocket` feed the request path.
//! `gateway::routing` selects accounts, `gateway::attempt` prepares and sends requests through
//! [`Provider`], and [`transport`] supplies the upstream clients. [`formats`] parses and renders each
//! wire format through the shared types in [`ir`]. `gateway::stream` handles streamed output and failover.
//!
//! [`auth`] stores accounts, [`auth::oauth`] signs them in, and [`auth::native`] shares logins with their original clients.
//! [`config`] holds settings. `history` reconstructs Responses conversations, and [`compaction`] encodes
//! their summaries. `models` stores upstream model metadata, while `models::client` shapes it for clients.
//! [`observability`] records request evidence and serves history queries; [`pricing`] estimates costs.
//! [`accounts`] applies account changes and updates settings. [`diagnostics`] returns health-check results,
//! [`auth::oauth::BrowserLogin`] owns browser sign-in sessions, and [`runtime::Server`] owns the server lifecycle.
//!
//! The binary in `main.rs` calls `cli::run`. The `cli/` folder owns command definitions, prompts, output,
//! process signals, and OS service integration. It is compiled only into the binary. Shared operations return data.

pub mod accounts;
pub mod auth;
pub mod compaction;
pub mod config;
pub mod diagnostics;
pub mod document;
pub mod error;
pub mod formats;
pub mod gateway;
pub mod ir;
pub mod observability;
pub mod pricing;
pub mod providers;
pub mod quota;
pub mod runtime;
pub mod sse;
pub mod thinking;
pub mod transport;
pub mod usage;

mod history;
pub(crate) mod management;
mod models;

pub use error::{Error, Result};
pub use gateway::{Gateway, Settings};
pub use providers::{Provider, Registry};
