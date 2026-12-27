//! The network's nodes in tables (docs/MULTI-NODE.md, "Overview"): the Overview's Now table, a
//! row per node in the list's order with a Total row (all of them and Zeal), and the Performance
//! page's analysis table, Efficiency or Peers, whose headers sort it. Each node's state, height and
//! peer count follow its tick; the rest follows the status document, which the page asks for
//! every 30 s while it is shown.

use std::{
    cmp::Ordering,
    time::{Duration, SystemTime},
};

use launcher_types::{
    NodeId, NodeStats, Phase, Platform,
    status::{NodeStatus, PerBlock, StatusDoc, ZealStatus},
};
use leptos::prelude::*;

use crate::{
    app::{AppState, Tab},
    charts::node_class,
    components::{
        log_insights::local_hhmm, radio_choice::RadioChoice, zebrad_channel::ProgramChip,
    },
    format::{bytes, cores, cores_number, mem_bytes, rough_duration},
    herd_view,
    node_state::NodeState,
    node_summary::{Summary, summarize},
    series::time_of,
};
use launcher_types::thousands;

/// The group of columns the table shows, which its switch picks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Group {
    #[default]
    Efficiency,
    Peers,
}

/// A cell: its text, the value it sorts and is bolded by, and its tooltip (why it is empty).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cell {
    pub text: String,
    pub key: Option<f64>,
    pub title: String,
}

/// "—", with why.
fn dash(why: String) -> Cell {
    Cell {
        text: "—".to_owned(),
        key: None,
        title: why,
    }
}

/// What a node's cells read: its entry in the status document and its QUIC (P2P v2)
/// connections.
pub struct Facts<'a> {
    pub doc: Option<&'a NodeStatus>,
    /// When the status document was written (Unix seconds): a sync not done yet runs to it.
    pub at: u64,
    pub v2: Option<u32>,
}

/// Which of a column's values is bold: the lowest, among 2 rows or more that qualify.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Best {
    No,
    Lowest,
    /// Among full syncs (from height 0) only.
    FullSyncs,
    /// Among the rows of one storage mode, archive or pruned.
    SameMode,
}

/// A column: its header, the header's tooltip, how it is bolded, and its cell of a node.
type Column = (&'static str, &'static str, Best, fn(&Facts) -> Option<Cell>);

/// Seconds as `5 h`, `41 days`.
fn dur(secs: u64) -> String {
    rough_duration(Duration::from_secs(secs))
}

/// A count as an f64 to sort by.
fn num(value: u64) -> f64 {
    // Cast: counts here (bytes, seconds, heights) are below 2^53, exact in an f64.
    value as f64
}

/// A cell of `text`, sorted and bolded by `key`.
fn cell(text: String, key: impl Into<Option<f64>>) -> Option<Cell> {
    Some(Cell {
        text,
        key: key.into(),
        title: String::new(),
    })
}

/// Bytes a second, `—` when not measured.
fn per_sec(value: Option<u64>) -> String {
    value.map_or_else(|| "—".to_owned(), |v| format!("{}/s", bytes(v)))
}

/// A count of ms: to 0.1 below 100, whole with separators from there.
fn ms(value: f64) -> String {
    // Cast: not negative here, and `as` saturates.
    if value < 100.0 {
        format!("{value:.1}")
    } else {
        thousands(value.round() as u64)
    }
}

/// Bytes a block: `1.2 MB/block`.
fn per_block(value: u64) -> String {
    format!("{}/block", bytes(value))
}

/// A cost per block over the sync, `pick`ed; under its 1,000 blocks, why not.
fn sync_cost(f: &Facts, pick: fn(&PerBlock) -> Option<u64>) -> Option<Cell> {
    let d = f.doc?;
    let Some(costs) = d.efficiency.and_then(|e| e.sync) else {
        let so_far = thousands(d.height?.saturating_sub(d.sync?.start_height?));
        return Some(dash(format!("{so_far} blocks so far; it needs 1,000")));
    };
    let value = pick(&costs)?;
    cell(per_block(value), num(value))
}

/// A TCP-only peer cell, whose title counts the QUIC (P2P v2) connections it leaves out.
fn tcp(text: String, key: f64, title: String, v2: Option<u32>) -> Option<Cell> {
    let quic = v2.filter(|n| *n > 0);
    let quic = quic.map_or_else(String::new, |n| {
        format!(" {n} QUIC (P2P v2) connections are not counted here.")
    });
    Some(Cell {
        title: format!("{title}{quic}"),
        ..cell(text, key)?
    })
}

const EFFICIENCY: [Column; 8] = [
    (
        "Sync time",
        "To SYNCED, or to now: wall · running",
        Best::No,
        |f| {
            let s = f.doc?.sync?;
            let Some(wall) = s.wall_secs else {
                // Still syncing: from its first start to now, its running time not known yet.
                let wall = f.at.saturating_sub(s.first_started_at);
                return cell(format!("{} so far", dur(wall)), num(wall));
            };
            let running = s.run_secs.map_or_else(|| "—".to_owned(), dur);
            let mut text = format!("{} · {running} running", dur(wall));
            if let Some(from) = s.start_height.filter(|h| *h > 0) {
                text.push_str(&format!(" · partial from {}", thousands(from)));
            }
            if let (Some(sibling), Some(other)) = (s.sibling_cores, s.elsewhere_cores) {
                let (sibling, other) = (cores_number(sibling), cores_number(other));
                text.push_str(&format!(
                    " · +{sibling} cores from your other nodes · +{other} elsewhere"
                ));
            }
            cell(text, num(wall))
        },
    ),
    (
        "Sync CPU",
        "CPU-seconds per 1,000 blocks",
        Best::FullSyncs,
        |f| {
            let d = f.doc?;
            let Some(costs) = d.efficiency.and_then(|e| e.sync) else {
                return sync_cost(f, |_| None);
            };
            let cpu = costs.cpu_secs_per_kblock;
            cell(format!("{cpu:.1} CPU-s"), cpu)
        },
    ),
    (
        "Sync written",
        "Bytes written per block",
        Best::FullSyncs,
        |f| sync_cost(f, |p| Some(p.written_per_block)),
    ),
    (
        "Sync net in",
        "Bytes received per block",
        Best::FullSyncs,
        |f| sync_cost(f, |p| p.net_in_per_block),
    ),
    (
        "CPU at tip",
        "% of a core at the tip in 24 h",
        Best::Lowest,
        |f| {
            let day = f.doc?.day?;
            let (pct, peak) = (day.cpu_pct?, mem_bytes(day.window.rss_peak));
            let title = format!("Peak memory {peak} over {:.1} h at the tip", day.hours);
            Some(Cell {
                title,
                ..cell(format!("{pct:.1} %"), pct)?
            })
        },
    ),
    (
        "Written at tip",
        "Bytes written per block there",
        Best::Lowest,
        |f| {
            let d = f.doc?;
            let Some(tip) = d.efficiency.and_then(|e| e.tip_24h) else {
                let blocks = thousands(d.day?.window.blocks);
                return Some(dash(format!(
                    "{blocks} blocks at the tip so far; it needs 100"
                )));
            };
            let written = tip.written_per_block;
            cell(per_block(written), num(written))
        },
    ),
    ("Data", "Its data per block", Best::SameMode, |f| {
        let d = f.doc?;
        let per = d.efficiency?.data_per_block?;
        let mode = if d.pruned { "pruned" } else { "archive" };
        cell(format!("{} · {mode}", per_block(per)), num(per))
    }),
    (
        "Restarts",
        "Automatic restarts since Zeal started",
        Best::Lowest,
        |f| {
            let restarts = f.doc?.restarts;
            cell(restarts.to_string(), f64::from(restarts))
        },
    ),
];

const PEERS: [Column; 5] = [
    (
        "Turned away (TCP)",
        "Failed TCP handshakes per hour",
        Best::No,
        |f| {
            let [obsolete, timeout, other] = f.doc?.peer_set?.turned_away_24h?;
            let hourly = (f64::from(obsolete) + f64::from(timeout) + f64::from(other)) / 24.0;
            let title = format!(
                "In 24 h: obsolete version {obsolete} · timeout {timeout} · other {other}."
            );
            tcp(format!("{hourly:.1}/h"), hourly, title, f.v2)
        },
    ),
    (
        "TCP handshake",
        "Mean of the successful ones in 24 h",
        Best::No,
        |f| {
            let ms = f.doc?.peer_set?.handshake_ms_24h?;
            tcp(
                format!("{} ms", thousands(ms)),
                num(ms),
                String::new(),
                f.v2,
            )
        },
    ),
    (
        "Ping RTT",
        "p50 · p90, and pings waiting over 10 s",
        Best::No,
        |f| {
            let set = f.doc?.peer_set?;
            let [p50, p90] = set.rtt_ms?;
            let text = format!("{p50} · {p90} ms · stalled {}", set.ping_stalled);
            cell(text, f64::from(p50))
        },
    ),
    (
        "Per peer at tip",
        "Per peer·minute, and its mean peers",
        Best::Lowest,
        |f| {
            let w = f.doc?.day?.window;
            if w.peer_secs == 0 || w.secs == 0 {
                return Some(dash("No peer at the tip in 24 h".to_owned()));
            }
            let minutes = num(w.peer_secs) / 60.0;
            let net = num(w.net_bytes) / minutes;
            let cpu = w
                .cpu_secs
                .map_or_else(|| "—".to_owned(), |c| ms(c * 1_000.0 / minutes));
            let peers = num(w.peer_secs) / num(w.secs);
            // Cast: not negative here, and `as` saturates.
            let bytes = bytes(net.round() as u64);
            let text = format!("{bytes}/peer·min · {cpu} CPU-ms · {peers:.1} peers");
            cell(text, net)
        },
    ),
    ("Open files", "Open now / its soft limit", Best::No, |f| {
        let now = f.doc?.now?;
        let fds = now.fds?;
        let limit = now
            .fd_limit
            .map_or_else(String::new, |l| format!(" / {}", thousands(l)));
        cell(format!("{}{limit}", thousands(fds)), f64::from(fds))
    }),
];

/// The columns of `group`.
fn columns(group: Group) -> &'static [Column] {
    match group {
        Group::Efficiency => &EFFICIENCY,
        Group::Peers => &PEERS,
    }
}

/// A node's row: its id, its place in the network's list, its storage mode, whether it synced
/// from height 0, and its cells with whether each is bold.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: NodeId,
    pub place: usize,
    pub pruned: Option<bool>,
    pub full: bool,
    pub stalled: bool,
    pub cells: Vec<(Cell, bool)>,
}

/// `group`'s rows of `facts`, each with its place in the list; in each bolded column the lowest
/// value is bold where 2 rows or more qualify and another is higher. When two full syncs ran beside loads elsewhere on
/// the computer that differ by over 1 core and over 25 %, their Sync time says so.
pub fn rows(group: Group, facts: &[(NodeId, Facts)]) -> Vec<Row> {
    let columns = columns(group);
    let mut rows: Vec<Row> = (facts.iter().enumerate())
        .map(|(place, (id, f))| Row {
            id: id.clone(),
            place,
            pruned: f.doc.map(|d| d.pruned),
            full: f.doc.and_then(|d| d.sync?.start_height) == Some(0),
            stalled: f.doc.is_some_and(|d| d.stalled),
            cells: (columns.iter())
                .map(|(.., cell)| (cell(f).unwrap_or_else(|| dash(String::new())), false))
                .collect(),
        })
        .collect();
    for (k, &(_, _, best, _)) in columns.iter().enumerate() {
        let fits = |row: &Row, other: &Row| match best {
            Best::No => false,
            Best::Lowest => true,
            Best::FullSyncs => row.full && other.full,
            Best::SameMode => row.pruned == other.pruned,
        };
        let bold: Vec<bool> = (rows.iter())
            .map(|row| {
                let Some(key) = row.cells[k].0.key else {
                    return false;
                };
                let peers: Vec<f64> = (rows.iter())
                    .filter(|other| fits(row, other))
                    .filter_map(|other| other.cells[k].0.key)
                    .collect();
                peers.iter().all(|other| key <= *other) && peers.iter().any(|other| key < *other)
            })
            .collect();
        rows.iter_mut()
            .zip(bold)
            .for_each(|(row, bold)| row.cells[k].1 = bold);
    }
    let elsewhere: Vec<f64> = (facts.iter())
        .filter(|(_, f)| f.doc.and_then(|d| d.sync?.start_height) == Some(0))
        .filter_map(|(_, f)| f.doc?.sync?.elsewhere_cores)
        .collect();
    let lo = elsewhere.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = elsewhere.iter().copied().fold(0.0, f64::max);
    if group == Group::Efficiency && hi - lo > 1.0 && hi - lo > 0.25 * hi {
        for row in rows.iter_mut().filter(|row| row.full) {
            let sync_time = &mut row.cells[0].0.text;
            sync_time.push_str(" · synced under different load");
        }
    }
    rows
}

/// The ids of `rows` sorted by the column at `by`, reversed when asked, with empty values last;
/// in the list's order without one.
pub fn order(rows: &[Row], by: Option<(usize, bool)>) -> Vec<NodeId> {
    let mut sorted: Vec<&Row> = rows.iter().collect();
    if let Some((k, reversed)) = by {
        let key = |row: &Row| row.cells.get(k).and_then(|(cell, _)| cell.key);
        sorted.sort_by(|a, b| match (key(a), key(b)) {
            (Some(a), Some(b)) if reversed => b.total_cmp(&a),
            (Some(a), Some(b)) => a.total_cmp(&b),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        });
    }
    sorted.into_iter().map(|row| row.id.clone()).collect()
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

/// The network's nodes compared by efficiency or by their peers, a column at a time sortable,
/// from `doc`: the Performance page's.
#[component]
pub fn NodeTable(doc: RwSignal<Option<StatusDoc>>) -> impl IntoView {
    let state = AppState::get();
    let group = state.overview_group;
    let sort = RwSignal::new(None::<(usize, bool)>);
    let table = Memo::new(move |_| {
        let v2 = |n: &NodeState| n.metrics.with(|m| m.as_ref()?.peers.as_ref()?.v2);
        let ticks: Vec<_> = (state.scoped_nodes().iter())
            .map(|n| (n.id(), v2(n)))
            .collect();
        doc.with(|doc| {
            let entry = |id: &NodeId| doc.as_ref()?.nodes.iter().find(|n| n.id == *id);
            let facts: Vec<(NodeId, Facts)> = (ticks.iter())
                .map(|(id, v2)| {
                    let facts = Facts {
                        doc: entry(id),
                        at: doc.as_ref().map_or(0, |doc| doc.updated_at),
                        v2: *v2,
                    };
                    (id.clone(), facts)
                })
                .collect();
            rows(group.get(), &facts)
        })
    });
    let sorted = Memo::new(move |_| table.with(|rows| order(rows, sort.get())));
    // The nodes in the table's order, each row kept as it moves.
    let each = move || {
        let nodes = state.scoped_nodes();
        let node = |id: NodeId| nodes.iter().find(|n| n.id() == id).copied();
        sorted
            .get()
            .into_iter()
            .filter_map(node)
            .collect::<Vec<_>>()
    };
    let header = move |(k, &(name, title, ..)): (usize, &Column)| {
        let sorted = move || {
            sort.get()
                .filter(|(by, _)| *by == k)
                .map(|(_, reversed)| reversed)
        };
        let aria = move || match sorted() {
            Some(true) => "descending",
            Some(false) => "ascending",
            None => "none",
        };
        let click = move |_| sort.set(Some((k, sorted() == Some(false))));
        view! { <th scope="col" aria-sort=aria title=title><button type="button" class="link" on:click=click>{name}</button></th> }
    };
    let options = vec![
        (Group::Efficiency, "Efficiency", ""),
        (Group::Peers, "Peers", ""),
    ];
    let pick = Callback::new(move |picked| {
        group.set(picked);
        sort.set(None);
    });
    view! {
        <section class="card overview-table overview-wide" aria-labelledby="overview-compare">
            <h3 id="overview-compare">"Efficiency"</h3>
            <div class="radio-row" role="radiogroup" aria-label="Columns">
                <RadioChoice name="overview-group" options selected=Signal::derive(move || Some(group.get())) on_select=pick />
            </div>
            <div class="table-scroll"><table class="chart-table overview-compare">
                <thead><tr>
                    <th scope="col">"Node"</th>
                    <th scope="col">"State"</th>
                    {move || columns(group.get()).iter().enumerate().map(header).collect_view()}
                </tr></thead>
                <tbody>
                    <For each=each key=NodeState::id let:node>
                        <NodeRow node rows=table />
                    </For>
                </tbody>
            </table></div>
            <p class="muted">"The lowest figure is bold: syncs from height 0 only, data among one storage mode. Peer figures count TCP only."</p>
        </section>
    }
}

/// A node's row: its colour, name (which opens its Dashboard), program and storage mode; its
/// state; then its cells.
#[component]
fn NodeRow(node: NodeState, rows: Memo<Vec<Row>>) -> impl IntoView {
    let state = AppState::get();
    let id = node.id();
    let row = Memo::new(move |_| rows.with(|rows| rows.iter().find(|row| row.id == id).cloned()));
    let summary = Memo::new(move |_| {
        let (now, woke_at) = (state.now.get(), state.woke_at.get());
        node.status.with(|status| {
            node.stats
                .with(|stats| summarize(status, stats.as_ref(), now, woke_at))
        })
    });
    let open = move |_| {
        state.selected.set(node);
        state.tab.set(Tab::Dashboard);
    };
    let herd = move || {
        let (network, id) = node.info.with(|info| (info.network, info.id.clone()));
        herd_view::node_state(state.herd_of(network).as_ref(), &id)
    };
    let cells = move || {
        let row = row.get()?;
        Some(row.cells.into_iter().map(|(cell, bold)| view! { <td class:overview-best=bold title=cell.title>{cell.text}</td> }).collect_view())
    };
    view! {
        <tr>
            <th scope="row" class="overview-node">
                <span class=move || format!("chart-key {}", node_class(row.get().map_or(0, |r| r.place))) aria-hidden="true"></span>
                <button type="button" class="link" on:click=open>{move || node.info.with(|info| info.name.clone())}</button>
                {move || node.info.with(|info| view! { <ProgramChip kind=info.kind program=info.program.clone() /> })}
                {move || row.get()?.pruned.map(|pruned| view! { <span class="chip">{if pruned { "pruned" } else { "archive" }}</span> })}
            </th>
            <td class="overview-state">
                <span title=move || summary.with(|s| s.text.clone())>{move || summary.with(|s| s.short.clone())}</span>
                {move || herd().map(|(word, sentence, tone)| view! { <span class=tone.class() title=sentence><span class="herd-word">{word}</span></span> })}
                {move || row.get()?.stalled.then(|| view! { <span class="herd-tone-problem"><span class="herd-word">"STALLED"</span></span> })}
            </td>
            {cells}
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

    fn facts(doc: &StatusDoc) -> Vec<(NodeId, Facts<'_>)> {
        (doc.nodes.iter())
            .map(|n| {
                (
                    n.id.clone(),
                    Facts {
                        doc: Some(n),
                        at: doc.updated_at,
                        v2: None,
                    },
                )
            })
            .collect()
    }

    fn texts(row: &Row) -> Vec<&str> {
        row.cells
            .iter()
            .map(|(cell, _)| cell.text.as_str())
            .collect()
    }

    /// The mock's nodes all have the same figures, so none is bold; the lowest is bold among
    /// full syncs only, and data per block among one storage mode.
    #[test]
    fn the_lowest_efficiency_figure_is_bold_among_the_rows_that_qualify() {
        let mut doc = doc();
        let bold =
            |rows: &[Row], k: usize| rows.iter().map(|row| row.cells[k].1).collect::<Vec<_>>();
        let rows = super::rows(Group::Efficiency, &facts(&doc));
        assert!(
            rows.iter()
                .all(|row| row.cells.iter().all(|(_, bold)| !bold))
        );
        assert_eq!(
            texts(&rows[1])[1..4],
            ["50.0 CPU-s", "250.0 kB/block", "100.0 kB/block"]
        );
        assert_eq!(texts(&rows[1])[6], "100.0 kB/block · pruned");
        let cheaper = |node: &mut NodeStatus, by: f64, data: u64| {
            let costs = node
                .efficiency
                .as_mut()
                .and_then(|e| e.sync.as_mut())
                .expect("the mock's");
            costs.cpu_secs_per_kblock -= by;
            node.efficiency.as_mut().expect("the mock's").data_per_block = Some(data);
            node.restarts = 1;
        };
        cheaper(&mut doc.nodes[0], 20.0, 90_000);
        cheaper(&mut doc.nodes[2], 30.0, 95_000);
        doc.nodes[2].sync.as_mut().expect("the mock's").start_height = Some(5_000);
        let rows = super::rows(Group::Efficiency, &facts(&doc));
        assert_eq!(
            bold(&rows, 1),
            [true, false, false],
            "the partial sync is never bold"
        );
        assert_eq!(
            bold(&rows, 6),
            [true, false, false],
            "among the archives; the one pruned is alone"
        );
        assert_eq!(bold(&rows, 7), [false, true, false], "restarts");
        // Under 1,000 blocks: "—" and why.
        doc.nodes[1].efficiency = None;
        doc.nodes[1].sync.as_mut().expect("the mock's").start_height = Some(3_159_188);
        let rows = super::rows(Group::Efficiency, &facts(&doc));
        assert_eq!(texts(&rows[1])[1], "—");
        assert_eq!(
            rows[1].cells[1].0.title,
            "812 blocks so far; it needs 1,000"
        );
    }

    /// Two full syncs beside loads elsewhere that differ by over 1 core and over 25 % are
    /// marked; the other nodes' load is shown, never marked.
    #[test]
    fn syncs_under_different_loads_are_marked() {
        let mut doc = doc();
        let rows = super::rows(Group::Efficiency, &facts(&doc));
        assert!(texts(&rows[0])[0].ends_with("+1.0 cores from your other nodes · +0.5 elsewhere"));
        doc.nodes[1]
            .sync
            .as_mut()
            .expect("the mock's")
            .elsewhere_cores = Some(1.4);
        assert!(
            !texts(&super::rows(Group::Efficiency, &facts(&doc))[0])[0].contains("different load")
        );
        doc.nodes[1]
            .sync
            .as_mut()
            .expect("the mock's")
            .elsewhere_cores = Some(2.0);
        let rows = super::rows(Group::Efficiency, &facts(&doc));
        assert!(
            rows.iter()
                .all(|row| texts(row)[0].ends_with("synced under different load"))
        );
    }

    /// Sweep 5, W10: "Sync time" says "to SYNCED, or to now", so a node still syncing shows
    /// the time since its first start, to the document's, and sorts by it; it was "—".
    #[test]
    fn a_syncing_nodes_sync_time_runs_to_now() {
        let mut doc = doc();
        let started = doc.updated_at - 3_600;
        let sync = doc.nodes[0].sync.as_mut().expect("the mock's");
        (sync.first_started_at, sync.synced_at) = (started, None);
        (sync.wall_secs, sync.run_secs) = (None, None);
        (sync.sibling_cores, sync.elsewhere_cores) = (None, None);
        let rows = super::rows(Group::Efficiency, &facts(&doc));
        assert_eq!(texts(&rows[0])[0], "1 h so far");
        assert_eq!(rows[0].cells[0].0.key, Some(3_600.0));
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

    /// Peers reads the document; a sort puts empty values last either way.
    #[test]
    fn the_rows_sort_by_a_column_with_empty_values_last() {
        let mut doc = doc();
        doc.nodes[2].peer_set.as_mut().expect("the mock's").rtt_ms = None;
        let facts: Vec<(NodeId, Facts)> = (doc.nodes.iter())
            .map(|n| {
                let facts = Facts {
                    doc: Some(n),
                    at: doc.updated_at,
                    v2: Some(3),
                };
                (n.id.clone(), facts)
            })
            .collect();
        let ids = |order: Vec<NodeId>| order.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let names = ["zebrad-mainnet", "zakura-mainnet", "zebrad-testnet"];
        let peers = super::rows(Group::Peers, &facts);
        assert_eq!(ids(order(&peers, None)), names);
        assert_eq!(
            texts(&peers[0]),
            [
                "2.5/h",
                "180 ms",
                "95 · 310 ms · stalled 1",
                "520.8 kB/peer·min · 3,750 CPU-ms · 8.0 peers",
                "412 / 16,384"
            ]
        );
        assert!(
            peers[0].cells[0]
                .0
                .title
                .ends_with("3 QUIC (P2P v2) connections are not counted here.")
        );
        assert_eq!(texts(&peers[1])[4], "310 / 1,024");
        assert_eq!(
            ids(order(&peers, Some((2, true)))),
            [names[0], names[1], names[2]]
        );
        assert_eq!(
            ids(order(&peers, Some((2, false)))),
            [names[0], names[1], names[2]],
            "the empty RTT is last either way"
        );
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
