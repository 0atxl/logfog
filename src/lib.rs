//! LogFog — one sparse index, two faces.
//!
//! Raw logs stay on disk (or in a ring buffer for pipes). A packed block index
//! records offsets, timestamps, levels, and template ids. The browser explorer
//! and the agent CLI/MCP server read that same index.

pub mod cli;
pub mod contract;
pub mod drain;
pub mod engine;
pub mod follow;
pub mod index;
pub mod mcp;
pub mod parser;
pub mod query;
pub mod redact;
pub mod run;
pub mod session;
pub mod setup;
pub mod sources;
pub mod spool;
pub mod state;
pub mod timeutil;
pub mod tui;
pub mod types;
pub mod web;

pub use engine::Engine;
pub use types::{FacetValue, Level, Origin, SourceKind};

/// Thread-safe shared engine backed by a writer-fair `parking_lot::RwLock`.
pub type SharedEngine = std::sync::Arc<parking_lot::RwLock<Engine>>;

/// Wrap an `Engine` in a `SharedEngine`.
pub fn shared_engine(engine: Engine) -> SharedEngine {
    std::sync::Arc::new(parking_lot::RwLock::new(engine))
}
