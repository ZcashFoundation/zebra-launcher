//! What Zeal learns about a node's peers, in counts only.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How often Zeal asks each Running node for its connected peers (`getpeerinfo`).
pub const PEERS_EVERY: Duration = Duration::from_secs(60);

/// The most Running nodes of one network that a peer report compares: a node is a bit of a `u8`.
pub const MAX_COMPARED: usize = 8;

/// A node's address-book gauges from its metrics page ([`crate::MetricsSnapshot::peers`]):
/// zebrad's and Zakura's `candidate_set_*` families, and Zakura's P2P v2 connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerGauges {
    /// The book's entries by state: live, stale, pending, new and failed (`recently_live`,
    /// `disconnected`, `pending`, `gossiped` and `failed`). They add up to the book's size.
    pub book: [u16; 5],
    /// Zakura's P2P v2 connections (`zakura_p2p_conn_active`); `None` for zebrad.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v2: Option<u32>,
}
