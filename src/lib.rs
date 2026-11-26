//! ccch: the cache edge.
//!
//! One object store (an S3 bucket) holds the only complete copy of every cache. Each site runs an
//! edge: an S3 endpoint for the build tools that keeps hot copies on local disk, acknowledges a
//! write once it is safe on that disk and uploads it to the store in the background. One eviction
//! play governs every level (the edge's disk, foreign caches sharing that disk, and the store):
//! a cache grows into whatever fits and gives space back, coldest first, when others need it.

pub mod backend;
pub mod class;
pub mod config;
pub mod creds;
pub mod metrics;
pub mod play;
pub mod readlog;
pub mod seed;
pub mod server;
pub mod sigv4;
pub mod spool;
pub mod store;
pub mod sweep;
pub mod xml;

/// Seconds since the Unix epoch.
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
pub const TIB: f64 = GIB * 1024.0;
