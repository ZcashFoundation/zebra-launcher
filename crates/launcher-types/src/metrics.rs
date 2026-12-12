//! The metric families Zeal keeps from a node's metrics page: their wire names and the list
//! of them, and how often the page is read. The backend and the UI both read them.

use std::time::Duration;

/// How often the backend reads a running node's metrics page. The UI's words about when a
/// metric arrives are built from it.
pub const METRICS_INTERVAL: Duration = Duration::from_secs(30);

/// The wire names (underscores) of the series the dashboard derives from the history.
pub mod names {
    pub const READY_PEERS: &str = "pool_num_ready";
    pub const UNREADY_PEERS: &str = "pool_num_unready";
    pub const DOWNLOADS_IN_FLIGHT: &str = "sync_downloads_in_flight";
    pub const CHECKPOINT_HEIGHT: &str = "checkpoint_verified_height";
    pub const CHAIN_COUNT: &str = "state_memory_chain_count";
    pub const DISK_BYTES: &str = "zebra_state_rocksdb_total_disk_size_bytes";
    pub const MEMORY_BYTES: &str = "zebra_state_rocksdb_total_memory_size_bytes";
    pub const BLOCK_CACHE_BYTES: &str = "zebra_state_rocksdb_block_cache_usage_bytes";
    pub const MEMPOOL_BYTES: &str = "zcash_mempool_size_bytes";
    pub const VERIFIED_BLOCKS: &str = "zcash_chain_verified_block_total";
    pub const NET_IN_BYTES: &str = "zcash_net_in_bytes_total";
    pub const NET_OUT_BYTES: &str = "zcash_net_out_bytes_total";
    pub const HANDSHAKE_FAILURES: &str = "zcash_net_peer_handshake_failures_total";
    pub const OBSOLETE_REFUSED: &str = "zcash_net_peers_obsolete";
}

/// The families a kept snapshot holds: everything the dashboard plots or derives over time.
pub const KEPT_FAMILIES: &[&str] = &[
    names::READY_PEERS,
    names::UNREADY_PEERS,
    names::DOWNLOADS_IN_FLIGHT,
    names::CHECKPOINT_HEIGHT,
    names::CHAIN_COUNT,
    names::DISK_BYTES,
    names::MEMORY_BYTES,
    names::BLOCK_CACHE_BYTES,
    names::MEMPOOL_BYTES,
    names::VERIFIED_BLOCKS,
    names::NET_IN_BYTES,
    names::NET_OUT_BYTES,
    names::HANDSHAKE_FAILURES,
    names::OBSOLETE_REFUSED,
];
