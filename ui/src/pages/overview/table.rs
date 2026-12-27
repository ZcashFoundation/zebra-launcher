//! The Overview's Now table (docs/MULTI-NODE.md, "Overview"): a row per node in the list's order
//! with a Total row (all of them and Zeal). Each node's state, height and peer count follow its
//! tick; the rest follows the status document, which the page asks for every 30 s while it is
//! shown.

use std::time::SystemTime;

use launcher_types::{
    NodeId, NodeStats, Phase, Platform,
    status::{NodeStatus, StatusDoc, ZealStatus},
};
use leptos::prelude::*;

use crate::{
    app::{AppState, Tab},
    components::log_insights::local_hhmm,
    format::{bytes, cores, mem_bytes},
    node_state::NodeState,
    node_summary::{Summary, summarize},
    series::time_of,
};
use launcher_types::thousands;

/// Bytes a second, `—` when not measured.
fn per_sec(value: Option<u64>) -> String {
    value.map_or_else(|| "—".to_owned(), |v| format!("{}/s", bytes(v)))
}

/// Zeal's own row: its CPU, memory and write rate, its requests to the nodes, and what network
/// crawling cost: today's bytes, and its CPU since it started; on macOS its WebKit processes are not counted, and Windows
/// measures no CPU.
pub fn zeal_text(
    zeal: &ZealStatus,
    updated_at: u64,
    platform: Option<Platform>,
    hhmm: fn(SystemTime) -> String,
) -> String {
    let cpu = match (zeal.cpu_cores, platform) {
        (_, Some(Platform::Windows)) | (None, _) => "CPU not measured".to_owned(),
        (Some(cpu), Some(Platform::Macos)) => format!("{} (WebKit not counted)", cores(cpu)),
        (Some(cpu), _) => cores(cpu),
    };
    let mut parts = vec![cpu];
    parts.extend(zeal.rss.map(mem_bytes));
    parts.push(format!("writes {}", per_sec(zeal.written_bps)));
    parts.extend(
        zeal.requests_per_min
            .map(|r| format!("{r} requests a minute to its nodes")),
    );
    if let Some(p2p) = zeal.p2p {
        // Casts: Unix seconds and ms below 2^53, exact in an f64.
        let since = time_of(p2p.since as f64).map_or_else(|| "—".to_owned(), hhmm);
        let secs = updated_at.saturating_sub(p2p.since);
        let share = (secs > 0).then(|| p2p.cpu_ms as f64 / 10.0 / secs as f64);
        let share = share.map_or_else(String::new, |s| {
            format!(" · {s:.2} % of a core since {since}")
        });
        // The bytes are today's, against the daily budget (`P2pCost`), as the map says.
        parts.push(format!(
            "P2P today: {} in · {} out{share}",
            bytes(p2p.bytes_in),
            bytes(p2p.bytes_out)
        ));
    }
    parts.join(" · ")
}

/// A node's figures now, as the Now table and its Total row add them: its CPU, memory, data,
/// disk I/O (read and written) and network traffic (in and out), each a second.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NowFigures {
    pub cpu: Option<f64>,
    pub rss: Option<u64>,
    pub data: Option<u64>,
    pub disk: Option<u64>,
    pub net: Option<u64>,
}

/// The sum of the values known, `None` while none is.
fn add<T: std::ops::Add<Output = T>>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, b) => a.or(b),
    }
}

impl NowFigures {
    /// A node's, from its entry in the status document; only its data while it does not run
    /// (`live`), as its last run's rates are not now.
    pub fn of(doc: Option<&NodeStatus>, live: bool) -> Self {
        let data = doc.and_then(|d| d.data_bytes);
        let Some(now) = doc.and_then(|d| d.now).filter(|_| live) else {
            return NowFigures {
                data,
                ..NowFigures::default()
            };
        };
        NowFigures {
            cpu: now.cpu_cores,
            rss: now.rss,
            data,
            disk: add(now.read_bps, now.write_bps),
            net: add(now.net_in_bps, now.net_out_bps),
        }
    }

    /// Zeal's own: it writes, and its reads and traffic are not measured.
    pub fn zeal(zeal: &ZealStatus) -> Self {
        NowFigures {
            cpu: zeal.cpu_cores,
            rss: zeal.rss,
            disk: zeal.written_bps,
            ..NowFigures::default()
        }
    }

    fn plus(self, other: Self) -> Self {
        NowFigures {
            cpu: add(self.cpu, other.cpu),
            rss: add(self.rss, other.rss),
            data: add(self.data, other.data),
            disk: add(self.disk, other.disk),
            net: add(self.net, other.net),
        }
    }

    /// The sum of `all`.
    pub fn total(all: impl IntoIterator<Item = Self>) -> Self {
        all.into_iter().fold(NowFigures::default(), Self::plus)
    }

    /// Its cells: CPU, Memory, Chain size, Disk I/O, Network.
    pub fn cells(&self) -> [String; 5] {
        let dash = || "—".to_owned();
        [
            self.cpu.map_or_else(dash, cores),
            self.rss.map_or_else(dash, mem_bytes),
            self.data.map_or_else(dash, bytes),
            per_sec(self.disk),
            per_sec(self.net),
        ]
    }
}

/// A node's Sync cell and its title, from its live state, so the two never disagree: its height
/// and how far it is ("3,160,000 · at tip", "2,950,000 · 94 %"), or its state in a word.
pub fn sync_cell(summary: &Summary, stats: Option<&NodeStats>) -> (String, String) {
    let height = stats
        .filter(|_| summary.progress.is_some())
        .map(|s| s.height);
    let text = match height {
        Some(height) => format!("{} · {}", thousands(height), summary.short),
        None => summary.short.clone(),
    };
    (text, summary.text.clone())
}

/// A node's Peers cell and its title: how many, then inbound and outbound.
pub fn peers_cell(stats: Option<&NodeStats>, doc: Option<&NodeStatus>) -> (String, String) {
    let Some(stats) = stats else {
        return ("—".to_owned(), String::new());
    };
    let set = doc.and_then(|d| d.peer_set);
    let title = set.map_or_else(String::new, |p| {
        format!("{} inbound · {} outbound", p.inbound, p.outbound)
    });
    (stats.peers.to_string(), title)
}

/// The columns of the Now table after Node.
const NOW_COLUMNS: [(&str, &str); 7] = [
    ("Sync", "Its height and how far it has synced"),
    (
        "Peers",
        "Connected peers; inbound and outbound in the tooltip",
    ),
    ("CPU", "Cores over the last minute"),
    ("Memory", "In use now"),
    ("Chain size", "Its data folder on disk"),
    ("Disk I/O", "Read and written a second"),
    ("Network", "Received and sent a second"),
];

/// What the network's nodes do and cost now: a row each, a Total row of all of them and Zeal,
/// and Zeal's own figures in one line under it.
#[component]
pub fn NowTable(doc: RwSignal<Option<StatusDoc>>) -> impl IntoView {
    let state = AppState::get();
    let live = |node: &NodeState| {
        node.status
            .with(|s| matches!(s.phase, Phase::Starting | Phase::Running | Phase::Stopping))
    };
    let total = Memo::new(move |_| {
        let nodes = state.scoped_nodes();
        doc.with(|doc| {
            let doc = doc.as_ref();
            let entry = |id: &NodeId| doc?.nodes.iter().find(|n| n.id == *id);
            let figures = (nodes.iter()).map(|n| NowFigures::of(entry(&n.id()), live(n)));
            let zeal = doc.map(|doc| NowFigures::zeal(&doc.zeal));
            NowFigures::total(figures.chain(zeal)).cells()
        })
    });
    let zeal = move || {
        let platform = state
            .scoped_nodes()
            .first()?
            .resources
            .with(|r| Some(r.as_ref()?.platform));
        doc.with(|doc| {
            doc.as_ref()
                .map(|doc| zeal_text(&doc.zeal, doc.updated_at, platform, local_hhmm))
        })
    };
    view! {
        <section class="card overview-now" aria-labelledby="overview-now">
            <h3 id="overview-now">"Now"</h3>
            <div class="table-scroll"><table class="chart-table overview-now-table">
                <thead><tr>
                    <th scope="col">"Node"</th>
                    {NOW_COLUMNS.map(|(name, title)| view! { <th scope="col" title=title>{name}</th> }).collect_view()}
                </tr></thead>
                <tbody>
                    <For each=move || state.scoped_nodes() key=NodeState::id let:node>
                        <NowRow node doc />
                    </For>
                    <tr class="overview-total">
                        <th scope="row">"Total"</th>
                        <td></td>
                        <td></td>
                        {move || total.get().map(|cell| view! { <td>{cell}</td> }).collect_view()}
                    </tr>
                </tbody>
            </table></div>
            <p class="muted overview-caption">{move || zeal().map(|text| format!("Total includes Zeal: {text}"))}</p>
        </section>
    }
}

/// A node's row of the Now table: its dot, in its problem's tone or its state's, and its name,
/// which opens its Dashboard; then its figures.
#[component]
fn NowRow(node: NodeState, doc: RwSignal<Option<StatusDoc>>) -> impl IntoView {
    let state = AppState::get();
    let id = node.id();
    let summary = Memo::new(move |_| {
        let (now, woke_at) = (state.now.get(), state.woke_at.get());
        node.status.with(|status| {
            node.stats
                .with(|stats| summarize(status, stats.as_ref(), now, woke_at))
        })
    });
    let tone = Memo::new(move |_| {
        let problem = doc.with(|doc| super::problems::problem_of(state, node, doc.as_ref()));
        problem.map_or_else(|| summary.with(|s| s.tone.class()), |p| p.class())
    });
    let cells = Memo::new(move |_| {
        let live = node
            .status
            .with(|s| matches!(s.phase, Phase::Starting | Phase::Running | Phase::Stopping));
        doc.with(|doc| {
            let entry = doc
                .as_ref()
                .and_then(|d| d.nodes.iter().find(|n| n.id == id));
            node.stats.with(|stats| {
                let sync = summary.with(|s| sync_cell(s, stats.as_ref()));
                let peers = peers_cell(stats.as_ref(), entry);
                let figures = NowFigures::of(entry, live);
                let [cpu, rss, data, disk, net] = figures.cells();
                let titles = entry.and_then(|e| e.now).filter(|_| live).map(|now| {
                    (
                        format!(
                            "Read {} · written {}",
                            per_sec(now.read_bps),
                            per_sec(now.write_bps)
                        ),
                        format!(
                            "In {} · out {}",
                            per_sec(now.net_in_bps),
                            per_sec(now.net_out_bps)
                        ),
                    )
                });
                let (disk_title, net_title) = titles.unwrap_or_default();
                [
                    sync,
                    peers,
                    (cpu, String::new()),
                    (rss, String::new()),
                    (data, String::new()),
                    (disk, disk_title),
                    (net, net_title),
                ]
            })
        })
    });
    let open = move |_| {
        state.selected.set(node);
        state.tab.set(Tab::Dashboard);
    };
    view! {
        <tr>
            <th scope="row" class="overview-node">
                <span class=move || format!("status-dot {}", tone.get()) aria-hidden="true"></span>
                <button type="button" class="link" on:click=open>{move || node.info.with(|info| info.name.clone())}</button>
            </th>
            {move || cells.get().map(|(text, title)| view! { <td title=title>{text}</td> }).collect_view()}
        </tr>
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use launcher_types::{Network, NodeInfo};

    use super::*;

    /// The mock's document of a zebrad and a Zakura on Mainnet, and a zebrad on Testnet.
    fn doc() -> StatusDoc {
        let info = |id: &str, kind, network| NodeInfo {
            id: NodeId::new(id).expect("a valid slug"),
            kind,
            network,
            ..crate::node_state::placeholder()
        };
        let nodes = [
            info(
                "zebrad-mainnet",
                launcher_types::NodeKind::Zebrad,
                Network::Mainnet,
            ),
            info(
                "zakura-mainnet",
                launcher_types::NodeKind::Zakura,
                Network::Mainnet,
            ),
            info(
                "zebrad-testnet",
                launcher_types::NodeKind::Zebrad,
                Network::Mainnet,
            ),
        ];
        crate::mock::nodes::status_doc(&nodes, UNIX_EPOCH + Duration::from_secs(1_765_000_000))
    }

    fn stats(height: u64) -> NodeStats {
        NodeStats {
            best: None,
            height,
            estimated_height: 3_160_010,
            verification_progress: 1.0,
            peers: 8,
            mempool_transactions: 0,
            chain: "main".into(),
            zebrad_version: "7.3.0".into(),
            warning: None,
            ready: None,
            eos: None,
            updated_at: UNIX_EPOCH,
        }
    }

    /// The Now table: a node's Sync from its live state, its figures from the document (only
    /// its data while it does not run), and a Total of the nodes and Zeal that adds read and
    /// written, in and out.
    #[test]
    fn the_now_table_reads_live_state_and_totals_with_zeal() {
        let doc = doc();
        let at_tip = Summary {
            tone: crate::node_summary::Tone::Ok,
            text: "At the tip".into(),
            short: "at tip".into(),
            progress: Some(100.0),
        };
        let tip = stats(3_160_000);
        assert_eq!(
            sync_cell(&at_tip, Some(&tip)),
            ("3,160,000 · at tip".to_owned(), "At the tip".to_owned())
        );
        let stopped = Summary {
            tone: crate::node_summary::Tone::Idle,
            text: "Stopped".into(),
            short: "stopped".into(),
            progress: None,
        };
        assert_eq!(sync_cell(&stopped, Some(&tip)).0, "stopped");
        assert_eq!(
            peers_cell(Some(&tip), Some(&doc.nodes[0])),
            ("8".to_owned(), "0 inbound · 8 outbound".to_owned())
        );
        assert_eq!(peers_cell(None, Some(&doc.nodes[0])).0, "—");

        let live = NowFigures::of(Some(&doc.nodes[0]), true);
        let now = doc.nodes[0].now.expect("the mock's");
        let read_write = now.read_bps.unwrap() + now.write_bps.unwrap();
        assert_eq!(live.disk, Some(read_write));
        assert_eq!(
            live.net,
            Some(now.net_in_bps.unwrap() + now.net_out_bps.unwrap())
        );
        let idle = NowFigures::of(Some(&doc.nodes[0]), false);
        assert_eq!(
            idle,
            NowFigures {
                data: doc.nodes[0].data_bytes,
                ..NowFigures::default()
            }
        );
        assert_eq!(idle.cells()[0], "—");

        let total = NowFigures::total([live, idle, NowFigures::zeal(&doc.zeal)]);
        assert_eq!(total.cpu, add(now.cpu_cores, doc.zeal.cpu_cores));
        assert_eq!(total.disk, Some(read_write + doc.zeal.written_bps.unwrap()));
        assert_eq!(
            total.data,
            Some(2 * doc.nodes[0].data_bytes.unwrap()),
            "a stopped node's data counts"
        );
        assert_eq!(NowFigures::total([]).cells()[4], "—");
    }

    /// Zeal's row: its CPU (not measured on Windows, WebKit not counted on macOS), memory,
    /// writes, requests, and crawling's cost: today's bytes, and its CPU since it started.
    #[test]
    fn zeals_row_names_its_own_cost() {
        let doc = doc();
        let text = zeal_text(&doc.zeal, doc.updated_at, Some(Platform::Linux), |_| {
            "14:05".to_owned()
        });
        // Sweep 5, W9: the bytes are today's (from 00:00 UTC, as the map says), and only the
        // CPU share is since crawling started.
        assert_eq!(
            text,
            "0.05 cores · 90 MiB · writes 10.0 kB/s · 36 requests a minute to its nodes · P2P today: 20.0 MB in · 5.0 MB out · 1.00 % of a core since 14:05"
        );
        assert!(
            zeal_text(&doc.zeal, doc.updated_at, Some(Platform::Windows), |_| {
                "14:05".to_owned()
            })
            .starts_with("CPU not measured")
        );
        assert!(
            zeal_text(&doc.zeal, doc.updated_at, Some(Platform::Macos), |_| {
                "14:05".to_owned()
            })
            .starts_with("0.05 cores (WebKit not counted)")
        );
    }
}
