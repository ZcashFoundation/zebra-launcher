//! Zeal's alerts (docs/ALERTS.md): what its rules raise about the nodes and their chains, for
//! the webhook, `events.jsonl`, the status document and the desktop's alert list.

use serde::{Deserialize, Serialize};

use crate::{Network, NodeId};

/// One alert.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    /// When it was raised, in Unix seconds.
    pub at: u64,
    pub kind: AlertKind,
    /// The network it is about; `None`, and absent on the wire, for one about Zeal itself, a
    /// volume or a release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<Network>,
    /// The node it is about; `None`, and absent on the wire, for one about a network or Zeal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeId>,
    /// One line, built only from typed values: the kind, node ids, the network, heights, hex
    /// hashes, the phase, exit classes and codes, counts and times. Never what a node or the
    /// system wrote, so it is safe to show and send anywhere.
    pub text: String,
    /// What the node or the system said about it, free text: an exit's detail, a panic message.
    /// Only the webhook and `events.jsonl` append it to `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// What an alert is about; docs/ALERTS.md says when each is raised. On the wire it is the
/// snake_case name (`chain_split`, ...), and an alert's text starts with it in capitals and
/// words ("CHAIN SPLIT"). Each clear follows its raise: SplitResolved after ChainSplit,
/// ChainResumed after ChainStalled, Recovered after Stalled, DiskOk after DiskLow, PeersOk after
/// NoOutbound, Spread after Concentrated, Reachable after Unreachable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    ChainSplit,
    SplitResolved,
    ChainStalled,
    ChainResumed,
    Stalled,
    Recovered,
    Synced,
    SyncTimeout,
    EndOfSupport,
    Retired,
    GaveUp,
    DiskLow,
    DiskOk,
    VerifyFailed,
    ZealError,
    NoOutbound,
    PeersOk,
    Concentrated,
    Spread,
    Unreachable,
    Reachable,
    Versions,
    Digest,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_alert_travels_without_an_empty_detail_node_or_network() {
        let alert = Alert {
            at: 1_765_000_000,
            kind: AlertKind::GaveUp,
            network: Some(Network::Mainnet),
            node: NodeId::new("zebrad-mainnet"),
            text: "GAVE UP zebrad-mainnet: port_in_use after 0 restarts".into(),
            detail: None,
        };
        let json = serde_json::to_value(&alert).unwrap();
        assert_eq!(json["kind"], "gave_up");
        assert_eq!(json["network"], "mainnet");
        assert!(json.get("detail").is_none());
        assert_eq!(serde_json::from_value::<Alert>(json).unwrap(), alert);
        // An alert about a network has no node; one about Zeal, no network either.
        for network in [Some(Network::Mainnet), None] {
            let alert = Alert {
                network,
                node: None,
                ..alert.clone()
            };
            let json = serde_json::to_value(&alert).unwrap();
            assert!(json.get("node").is_none(), "{json}");
            assert_eq!(json.get("network").is_some(), network.is_some(), "{json}");
            assert_eq!(serde_json::from_value::<Alert>(json).unwrap(), alert);
        }
    }
}
