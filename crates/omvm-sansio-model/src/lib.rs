//! VM settings and private network state, independent of storage and workers.
#![forbid(unsafe_code)]

pub mod config;
pub mod name;
pub mod network;
pub mod ports;

use std::error::Error;

pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
pub fn err(message: impl Into<String>) -> Box<dyn Error + Send + Sync> {
    message.into().into()
}

/// The version of what omvm keeps on disk: VM configurations, the base, and images.
/// Bump it according to the policy in `docs/development.md`.
pub const FORMAT: &str = "omvm-1";
