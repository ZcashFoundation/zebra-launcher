//! What Zeal learns about a node's peers, in counts only.

use std::time::Duration;

/// How often Zeal asks each Running node for its connected peers (`getpeerinfo`).
pub const PEERS_EVERY: Duration = Duration::from_secs(60);

/// The most Running nodes of one network that a peer report compares: a node is a bit of a `u8`.
pub const MAX_COMPARED: usize = 8;
