//! Shared types for pitwall: wire protocol, config, command policy, paths.

pub mod agents;
pub mod brief;
pub mod claude;
pub mod client;
pub mod config;
pub mod editor;
pub mod git;
pub mod hosts;
pub mod kitty;
pub mod mdhl;
pub mod notes;
pub mod paths;
pub mod policy;
pub mod prompt;
pub mod proto;
pub mod rename;
pub mod review;
pub mod servers;
pub mod shellenv;
pub mod tiller;
pub mod tiller_api;
pub mod tiller_iroh;
pub mod tiller_screen;
pub mod tree;
pub mod wire;
pub mod workflow;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
