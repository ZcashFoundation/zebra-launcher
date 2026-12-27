//! The Churn card (docs/PEERS.md): the peers that joined and left each compared node, from the
//! minute polls' differences, in one chart per node with inbound and outbound on one axis.

use std::time::SystemTime;

use launcher_types::{
    NodeId, PortRole,
    peers::PeerColumn,
    status::{NodeStatus, StatusDoc},
};
use leptos::prelude::*;

use super::{PeersPage, Style, chart, charts, history_charts, pick};
use crate::{charts::activity::Columns, node_state::NodeState};

/// The layers, in the order of [`PeerColumn::churn`]: the peers that joined, inbound then
/// outbound, above zero, and those that left below it.
const STYLES: [Style; 4] = [
    ("joined in", "peers-joined", "chart-pattern-solid", false),
    ("joined out", "peers-joined", "chart-pattern-light", false),
    ("left in", "peers-left", "chart-pattern-hatch", true),
    ("left out", "peers-left", "chart-pattern-dots", true),
];
/// The card's one-line caption; [`DETAIL`] is its tooltip.
const CAPTION: &str = "Peers that joined and left each minute · lower bounds";
/// What zebrad's `getpeerinfo` and the minute polls cannot see (DESIGN-PEERS §2.5).
const DETAIL: &str = "zebrad lists the peers that answered in the last 119 s, and Zeal asks \
    once a minute: a departure shows up to 2 minutes late, and a reconnect inside that window \
    or a session shorter than a minute is not seen.";
/// Under a node's inbound row while UNREACHABLE is open on its network (docs/PEERS.md).
const UNREACHABLE: &str = "No inbound peers in 6 h, on this node or your other nodes on this \
    network: other nodes cannot connect to this machine (NAT, a firewall, or a listen address \
    on 127.0.0.1). It reaches only the peers it dials, and seeders cannot list it.";

/// Each node's churn, inbound and outbound together, as a chart's columns in the nodes' order,
/// all on one scale.
fn churn(nodes: &[&[PeerColumn]], name: fn(SystemTime) -> String) -> Vec<Option<Columns>> {
    // PeerColumn::churn is joined in, joined out, left in, left out: the layers' order.
    charts(nodes, STYLES, |column: &PeerColumn| column.churn, name)
}

/// Why the node `id`, whose P2P port is `port`, had no inbound peer in its last 6 h of Running,
/// from the status document: no node of its network had one (UNREACHABLE), or another node of
/// its network has had one. Nothing while it is reachable or not known yet in its first 6 h, nor
/// while no node of its network has had one and UNREACHABLE waits for the others' 6 h.
fn not_reachable(doc: &StatusDoc, id: &NodeId, port: Option<u16>) -> Option<String> {
    let node = doc.nodes.iter().find(|node| node.id == *id)?;
    if node.peer_set?.reachable != Some(false) {
        return None;
    }
    let mut networks = doc.networks.iter();
    if networks.any(|network| network.network == node.network && network.unreachable) {
        return Some(UNREACHABLE.to_owned());
    }
    let had_inbound = |other: &NodeStatus| {
        let peers = other.peer_set;
        peers.is_some_and(|peers| peers.reachable == Some(true) || peers.inbound > 0)
    };
    let mut siblings = doc.nodes.iter();
    if !siblings.any(|other| other.network == node.network && other.id != *id && had_inbound(other))
    {
        return None;
    }
    let port = port.map_or_else(|| "its P2P port".to_owned(), |port| format!("port {port}"));
    Some(format!(
        "No inbound peers in 6 h. Your other node on this IP may hold the inbound slots \
         (Zebra-family peers keep one connection per IP), or {port} is not forwarded."
    ))
}

/// The Churn card of the `compared` nodes.
#[component]
pub(super) fn Churn(page: PeersPage, compared: Signal<Vec<NodeState>>) -> impl IntoView {
    // The node's name, and its connected peers in and out while it has a list, in either set.
    let head = move |node: NodeState| {
        let name = node.info.with(|info| info.name.clone());
        match page.peers(&node.id()).and_then(|peers| peers.connected) {
            Some([inbound, outbound]) => format!("{name}: {inbound} in, {outbound} out"),
            None => name,
        }
    };
    let all = history_charts(page, compared, churn);
    let node = move |node: NodeState| {
        let id = node.id();
        let reach = {
            let id = id.clone();
            move || {
                let port = node.info.with(|info| {
                    let p2p = info.ports.iter().find(|port| port.role == PortRole::P2p);
                    p2p.map(|p2p| p2p.port)
                });
                let text = page
                    .status
                    .with(|doc| not_reachable(doc.as_ref()?, &id, port));
                // The why is long: one line, the rest in its tooltip.
                text.map(|text| view! { <p class="muted" title=text>"No inbound peers in 6 h"</p> })
            }
        };
        view! {
            <div>
                <h4>{move || head(node)}</h4>
                {chart(pick(all, id), "Peers that joined and left", "No peer came or went")}
                {reach}
            </div>
        }
    };
    view! {
        <section class="card peers-card">
            <h2>"Churn"</h2>
            <p class="muted" title=DETAIL>{CAPTION}</p>
            <div class="peers-multiples">
                <For each=move || compared.get() key=NodeState::id children=node />
            </div>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use launcher_types::{Network, NodeInfo};

    use super::*;
    use crate::charts::activity::{Layer, geometry};

    /// A1: under a node's inbound row, why it had no inbound peer in 6 h, from the mock's status
    /// document of `?herd`: on Testnet no node had one (UNREACHABLE), on Mainnet Zakura did.
    #[test]
    fn the_caption_says_whether_the_other_nodes_had_inbound_peers() {
        let info = |id: &str, network| NodeInfo {
            id: NodeId::new(id).expect("a valid slug"),
            network,
            ..crate::node_state::placeholder()
        };
        let nodes = [
            info("zebrad-mainnet", Network::Mainnet),
            info("zakura-mainnet", Network::Mainnet),
            info("zebrad-mainnet-2", Network::Mainnet),
            info("zebrad-testnet", Network::Testnet),
            info("zakura-testnet", Network::Testnet),
        ];
        let now = UNIX_EPOCH + Duration::from_secs(1_765_000_000);
        let doc = crate::mock::nodes::status_doc(&nodes, now);
        let caption =
            |id: &str, port| not_reachable(&doc, &NodeId::new(id).expect("a valid slug"), port);
        assert_eq!(
            caption("zebrad-testnet", Some(18233)).as_deref(),
            Some(UNREACHABLE)
        );
        assert_eq!(
            caption("zebrad-mainnet", Some(8233)).as_deref(),
            Some(
                "No inbound peers in 6 h. Your other node on this IP may hold the inbound slots \
                 (Zebra-family peers keep one connection per IP), or port 8233 is not forwarded."
            )
        );
        // Reachable, or not known yet in its first 6 h (`reachable` is null): no caption.
        assert_eq!(caption("zakura-mainnet", Some(28233)), None);
        assert_eq!(caption("zebrad-mainnet-2", Some(38233)), None);

        // Its sibling is in its first 6 h with no inbound peer yet, so UNREACHABLE is not open
        // either: no caption, as no node holds the inbound slots. UNREACHABLE follows at its 6 h.
        let mut doc = crate::mock::nodes::status_doc(&[nodes[0].clone(), nodes[2].clone()], now);
        let id = NodeId::new("zebrad-mainnet").expect("a valid slug");
        assert_eq!(not_reachable(&doc, &id, Some(8233)), None);
        // Once that sibling has an inbound peer, it may hold the slots.
        let sibling = doc.nodes.iter_mut().find(|node| node.id == nodes[2].id);
        let peer_set = sibling.and_then(|node| node.peer_set.as_mut());
        peer_set
            .expect("the mock gives each node a peer set")
            .inbound = 1;
        let text = not_reachable(&doc, &id, Some(8233));
        assert!(text.is_some_and(|text| text.contains("Your other node")));
    }

    /// §4.6: the peers that joined, in and out, stand above zero and those that left below it,
    /// in one chart per node, and the nodes' charts share one scale.
    #[test]
    fn joins_stand_above_zero_and_departures_below_per_direction() {
        let column = |t, churn| PeerColumn {
            t,
            book: None,
            churn,
        };
        let a = [
            column(0, None),
            column(60, Some([3, 1, 2, 0])),
            column(120, Some([0, 4, 1, 5])),
        ];
        let b = [column(0, Some([20, 0, 0, 0])), column(60, Some([0; 4]))];
        let data = churn(&[&a, &b], |_| String::new());
        let [Some(a), Some(_)] = data.as_slice() else {
            panic!("one chart each for a and b: {data:?}");
        };
        let layers = |data: &Columns| {
            let layer = |layer: &Layer| (layer.label, layer.below, layer.values.clone());
            data.layers.iter().map(layer).collect::<Vec<_>>()
        };
        assert_eq!(
            layers(a),
            [
                ("joined in", false, vec![0, 3, 0]),
                ("joined out", false, vec![0, 1, 4]),
                ("left in", true, vec![0, 2, 1]),
                ("left out", true, vec![0, 0, 5])
            ]
        );
        assert_eq!(a.unknown, [true, false, false]);
        // b's 20 joined and a's 6 left (1 in and 5 out) set every chart's scale.
        assert!(data.iter().flatten().all(|data| data.reach == [20.0, 6.0]));
        let layout = geometry(a);
        assert!(layout.top >= 20 && layout.bottom <= -6, "{layout:?}");
    }
}
