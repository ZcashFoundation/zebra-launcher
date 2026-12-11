//! The implementations Zeal runs, as data: what differs between zebrad and Zakura when a node is
//! started, configured, read and measured (docs/MULTI-NODE.md, The kinds). A node's kind picks
//! its [`Impl`] with [`of`].

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::Path,
};

use launcher_types::{LogDialect, NodeKind, PortRole, metrics::names};

use crate::config::ManagedKeys;

/// What Zeal needs to know to run one implementation.
#[derive(Debug, PartialEq, Eq)]
pub struct Impl {
    pub kind: NodeKind,
    /// Its binary: the first word of its `--version` answer.
    pub program: &'static str,
    /// The file it is started with (`-c`), in the node's folder, whose keys Zeal manages.
    pub config_file: &'static str,
    /// The variables removed from its environment, by prefix, ignoring ASCII case: zebrad reads
    /// `ZEBRA_`, Zakura both `ZEBRA_` and `ZAKURA_`, and a key either does not know fails its
    /// configuration.
    pub scrub_env: &'static [&'static str],
    /// The variables set in its environment: no colour in the lines Zeal reads.
    pub set_env: &'static [(&'static str, &'static str)],
    /// How it names itself in its logs.
    pub dialect: LogDialect,
    /// Its metric families as zebrad names them, `(from, to)`: a `from` ending in `_` renames
    /// every family it starts, any other the one family it names. A family renamed onto one the
    /// page has adds its value to it.
    pub metric_renames: &'static [(&'static str, &'static str)],
    /// The roles of its ports: what [`NodeKind::default_ports`] gives the kind.
    pub roles: &'static [PortRole],
    /// Whether a node of it can keep only the recent blocks' transactions.
    pub prunable: bool,
}

/// Removed from every node's environment.
const SCRUB_ENV: &[&str] = &["ZEBRA_", "ZAKURA_", "ZEAL_"];

pub static ZEBRAD: Impl = Impl {
    kind: NodeKind::Zebrad,
    program: "zebrad",
    config_file: "zebrad.toml",
    scrub_env: SCRUB_ENV,
    set_env: &[
        ("ZEBRA_TRACING__USE_COLOR", "false"),
        ("ZEBRA_TRACING__FORCE_USE_COLOR", "false"),
    ],
    dialect: LogDialect::ZEBRAD,
    metric_renames: &[],
    roles: &[
        PortRole::P2p,
        PortRole::Rpc,
        PortRole::Metrics,
        PortRole::Health,
    ],
    prunable: false,
};

pub static ZAKURA: Impl = Impl {
    kind: NodeKind::Zakura,
    program: "zakurad",
    config_file: "zakura.toml",
    scrub_env: SCRUB_ENV,
    set_env: &[
        ("ZAKURA_TRACING__USE_COLOR", "false"),
        ("ZAKURA_TRACING__FORCE_USE_COLOR", "false"),
    ],
    dialect: LogDialect::ZAKURA,
    metric_renames: &[
        ("zakura_state_rocksdb_", "zebra_state_rocksdb_"),
        ("zakura_quic_bytes_received", names::NET_IN_BYTES),
        ("zakura_quic_bytes_received_total", names::NET_IN_BYTES),
        ("zakura_quic_bytes_sent", names::NET_OUT_BYTES),
        ("zakura_quic_bytes_sent_total", names::NET_OUT_BYTES),
    ],
    roles: &[
        PortRole::P2p,
        PortRole::Rpc,
        PortRole::Metrics,
        PortRole::Health,
        PortRole::Quic,
    ],
    prunable: true,
};

/// The implementation a node of `kind` runs.
pub fn of(kind: NodeKind) -> &'static Impl {
    match kind {
        NodeKind::Zebrad => &ZEBRAD,
        NodeKind::Zakura => &ZAKURA,
    }
}

impl Impl {
    /// Sets the managed keys only this implementation has on `keys`, for a node whose own
    /// folder is `folder`: Zakura's iroh identity in `<folder>/identity`, so nodes do not share
    /// one; its QUIC listener on every address at the node's `quic` port; and pruned storage
    /// for a pruned node, which keeps Zakura's minimum of 10,000 blocks of transactions.
    pub fn own_keys(&self, keys: &mut ManagedKeys, folder: &Path, quic: Option<u16>, prune: bool) {
        if self.kind == NodeKind::Zakura {
            keys.identity_dir = Some(folder.join("identity"));
            keys.quic_addr = quic.map(|port| SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)));
            keys.pruned = prune && self.prunable;
        }
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::Network;

    use super::*;

    /// The ports a node gets are its implementation's roles, on both networks.
    #[test]
    fn each_kinds_default_ports_have_its_roles() {
        for kind in NodeKind::ALL {
            for network in [Network::Mainnet, Network::Testnet] {
                let roles: Vec<PortRole> = kind
                    .default_ports(network)
                    .iter()
                    .map(|port| port.role)
                    .collect();
                assert_eq!(roles, of(kind).roles, "{kind:?} on {network:?}");
            }
        }
    }
}
