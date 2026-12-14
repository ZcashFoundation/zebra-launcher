//! Zeal's own Zcash P2P client, for Network crawling: its [`codec`], [`conn`] and [`crawl`] state.

use std::sync::atomic::AtomicU64;

pub mod codec;
pub mod conn;
pub mod crawl;

/// Zeal's P2P counts since it started, which outlive the crawler: bytes, dials, connections open
/// now, and the `getheaders`, `getblocks` and `getdata` requests that remotes sent.
#[derive(Debug, Default)]
pub struct P2pCounters {
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
    pub dials: AtomicU64,
    pub open: AtomicU64,
    pub asked: AtomicU64,
}
