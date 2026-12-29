//! DNS messages and TTL-based response caching.

mod cache;
pub mod wire;

pub use cache::DnsCache;
