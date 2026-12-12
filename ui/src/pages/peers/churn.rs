//! The Churn card (docs/PEERS.md): the peers that joined and left each compared node, inbound
//! and outbound apart, from the minute polls' differences.

use std::time::SystemTime;

use launcher_types::peers::{PeerColumn, PeerGauges, SetSource};
use leptos::prelude::*;

use super::{PeersPage, Style, chart, charts, gauges, held, share};
use crate::{
    charts::activity::Columns, components::log_insights::local_hhmm, format::thousands,
    node_state::NodeState,
};

/// A direction's layers: the peers that joined, above zero, and those that left, below it.
const STYLES: [Style; 2] = [
    ("joined", "peers-joined", "chart-pattern-solid", false),
    ("left", "peers-left", "chart-pattern-hatch", true),
];
/// What zebrad's `getpeerinfo` and the minute polls cannot see (DESIGN-PEERS §2.5).
const CAPTION: &str = "zebrad lists the peers that answered in the last 119 s, and Zeal asks \
    once a minute: a departure shows up to 2 minutes late, and a reconnect inside that window \
    or a session shorter than a minute is not seen. The counts are lower bounds.";

/// Each node's churn as two charts' columns, inbound then outbound, all on one scale.
fn churn(nodes: &[&[PeerColumn]], name: fn(SystemTime) -> String) -> Vec<[Option<Columns>; 2]> {
    // PeerColumn::churn is joined in, joined out, left in, left out.
    let direction = |out: usize| {
        let values = |column: &PeerColumn| column.churn.map(|c| [c[out], c[2 + out]]);
        charts(nodes, STYLES, values, name)
    };
    let mut all = [direction(0), direction(1)].concat();
    share(&mut all);
    let outbound = all.split_off(nodes.len());
    let pairs = all.into_iter().zip(outbound);
    pairs.map(|(inbound, out)| [inbound, out]).collect()
}

/// Zakura's caption for its P2P v2 connections, which `getpeerinfo` lists only when they were
/// upgraded from a legacy handshake (DESIGN-PEERS §2.5).
fn v2_caption(gauges: Option<PeerGauges>) -> Option<String> {
    let v2 = thousands(gauges?.v2.filter(|v2| *v2 > 0)?.into());
    let text = "P2P v2 connections; those not upgraded from a legacy handshake are not listed";
    Some(format!("{v2} {text}"))
}

/// The Churn card of the `compared` nodes.
#[component]
pub(super) fn Churn(page: PeersPage, compared: Signal<Vec<NodeState>>) -> impl IntoView {
    // The node's name, and its connected peers in and out while the report lists them.
    let head = move |node: NodeState| {
        let name = node.info.with(|info| info.name.clone());
        let peers = page.peers(&node.id());
        let connected = peers.filter(|peers| matches!(peers.source, SetSource::Connected { .. }));
        match connected.and_then(|peers| Some((peers.counts.inbound?, peers.counts.total))) {
            Some((inbound, all)) => {
                format!("{name}: {inbound} in, {} out", all.saturating_sub(inbound))
            }
            None => name,
        }
    };
    let caption =
        move |node| v2_caption(gauges(node)).map(|text| view! { <p class="muted">{text}</p> });
    // Drawn again when the history changes, not with each tick's gauges.
    let nodes = move || {
        let nodes = compared.get();
        page.history.with(|history| {
            let data = churn(&held(history.as_ref(), &nodes), local_hhmm);
            let node = |(node, [inbound, outbound]): (NodeState, [Option<Columns>; 2])| {
                view! {
                    <h3>{move || head(node)}</h3>
                    {move || caption(node)}
                    <div class="peers-multiples">
                        <div><h4>"Inbound"</h4>
                            {chart(inbound, "Inbound peers that joined and left", "No inbound peer came or went")}</div>
                        <div><h4>"Outbound"</h4>
                            {chart(outbound, "Outbound peers that joined and left", "No outbound peer came or went")}</div>
                    </div>
                }
            };
            nodes.into_iter().zip(data).map(node).collect_view()
        })
    };
    view! {
        <section class="card peers-card">
            <h2>"Churn"</h2>
            <p class="muted">{CAPTION}</p>
            {nodes}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::charts::activity::{Layer, geometry};

    /// §4.6: per direction, the peers that joined stand above zero and those that left below
    /// it, and every node's two charts share one scale.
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
        let [Some(inbound), Some(outbound)] = &data[0] else {
            panic!("two charts for a: {data:?}");
        };
        let layers = |data: &Columns| {
            let layer = |layer: &Layer| (layer.label, layer.below, layer.values.clone());
            data.layers.iter().map(layer).collect::<Vec<_>>()
        };
        assert_eq!(
            layers(inbound),
            [
                ("joined", false, vec![0, 3, 0]),
                ("left", true, vec![0, 2, 1])
            ]
        );
        assert_eq!(
            layers(outbound),
            [
                ("joined", false, vec![0, 1, 4]),
                ("left", true, vec![0, 0, 5])
            ]
        );
        assert_eq!(inbound.unknown, [true, false, false]);
        // b's 20 joined inbound and a's 5 left outbound set every chart's scale.
        assert!(
            data.iter()
                .flatten()
                .flatten()
                .all(|data| data.reach == [20.0, 5.0])
        );
        let layout = geometry(outbound);
        assert!(layout.top >= 20 && layout.bottom <= -5, "{layout:?}");
    }

    #[test]
    fn zakura_names_the_p2p_v2_connections_it_does_not_list() {
        let gauges = |v2| Some(PeerGauges { book: [0; 5], v2 });
        assert_eq!(
            v2_caption(gauges(Some(1_234))).as_deref(),
            Some(
                "1,234 P2P v2 connections; those not upgraded from a legacy handshake are not listed"
            )
        );
        assert_eq!(v2_caption(gauges(Some(0))), None, "the legacy stack");
        assert_eq!(v2_caption(gauges(None)), None, "zebrad");
        assert_eq!(v2_caption(None), None, "no metrics");
    }
}
