//! The Compare page's Efficiency table (docs/PERF.md, "The Compare page"): the network's nodes
//! compared by efficiency or by their peers, from the status document, whose headers sort it.
//! Each cell is the figure alone; its title says what it counts.

use std::{cmp::Ordering, time::Duration};

use launcher_types::{
    NodeId,
    status::{NodeStatus, PerBlock, StatusDoc},
};
use leptos::prelude::*;

use crate::{
    app::{AppState, Tab},
    charts::node_class,
    components::{radio_choice::RadioChoice, zebrad_channel::ProgramChip},
    format::{bytes, cores_number, mem_bytes, rough_duration},
    herd_view,
    node_state::NodeState,
    node_summary::summarize,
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

/// A count of ms: to 0.1 below 100, whole with separators from there.
fn ms(value: f64) -> String {
    // Cast: not negative here, and `as` saturates.
    if value < 100.0 {
        format!("{value:.1}")
    } else {
        thousands(value.round() as u64)
    }
}

/// A cell of `text`, sorted and bolded by `key`, with `title` saying what it counts.
fn titled(text: String, key: impl Into<Option<f64>>, title: String) -> Option<Cell> {
    Some(Cell {
        title,
        ..cell(text, key)?
    })
}

/// A cost per block over the sync, `pick`ed, `what` it counts; under its 1,000 blocks, why not.
fn sync_cost(f: &Facts, pick: fn(&PerBlock) -> Option<u64>, what: &str) -> Option<Cell> {
    let d = f.doc?;
    let Some(costs) = d.efficiency.and_then(|e| e.sync) else {
        let so_far = thousands(d.height?.saturating_sub(d.sync?.start_height?));
        return Some(dash(format!("{so_far} blocks so far; it needs 1,000")));
    };
    let value = pick(&costs)?;
    let text = bytes(value);
    titled(
        text.clone(),
        num(value),
        format!("{text} {what} per block over its sync"),
    )
}

/// A TCP-only peer cell, whose title counts the QUIC (P2P v2) connections it leaves out.
fn tcp(text: String, key: f64, title: String, v2: Option<u32>) -> Option<Cell> {
    let quic = v2.filter(|n| *n > 0);
    let quic = quic.map_or_else(String::new, |n| {
        format!(" {n} QUIC (P2P v2) connections are not counted here.")
    });
    titled(text, key, format!("{title}{quic}"))
}

/// The efficiency columns. Each cell is the figure alone; its title says what it counts and
/// how it was measured.
const EFFICIENCY: [Column; 8] = [
    (
        "Sync time",
        "To SYNCED, or to now while syncing",
        Best::No,
        |f| {
            let s = f.doc?.sync?;
            let Some(wall) = s.wall_secs else {
                // Still syncing: from its first start to now, its running time not known yet.
                let wall = f.at.saturating_sub(s.first_started_at);
                let title = format!("Still syncing: {} since its first start", dur(wall));
                return titled(dur(wall), num(wall), title);
            };
            let running = s.run_secs.map_or_else(|| "—".to_owned(), dur);
            let mut title = format!("{} to SYNCED · {running} of it running", dur(wall));
            if let Some(from) = s.start_height.filter(|h| *h > 0) {
                title.push_str(&format!(" · partial, from {}", thousands(from)));
            }
            if let (Some(sibling), Some(other)) = (s.sibling_cores, s.elsewhere_cores) {
                let (sibling, other) = (cores_number(sibling), cores_number(other));
                title.push_str(&format!(
                    " · +{sibling} cores from your other nodes · +{other} elsewhere"
                ));
            }
            titled(dur(wall), num(wall), title)
        },
    ),
    (
        "Sync CPU",
        "CPU-seconds per 1,000 blocks",
        Best::FullSyncs,
        |f| {
            let d = f.doc?;
            let Some(costs) = d.efficiency.and_then(|e| e.sync) else {
                return sync_cost(f, |_| None, "");
            };
            let cpu = costs.cpu_secs_per_kblock;
            let title = format!("{cpu:.1} CPU-seconds per 1,000 blocks over its sync");
            titled(format!("{cpu:.1} CPU-s"), cpu, title)
        },
    ),
    (
        "Sync written",
        "Bytes written per block",
        Best::FullSyncs,
        |f| sync_cost(f, |p| Some(p.written_per_block), "written"),
    ),
    (
        "Sync net in",
        "Bytes received per block",
        Best::FullSyncs,
        |f| sync_cost(f, |p| p.net_in_per_block, "received"),
    ),
    (
        "CPU at tip",
        "% of a core at the tip in 24 h",
        Best::Lowest,
        |f| {
            let day = f.doc?.day?;
            let (pct, peak) = (day.cpu_pct?, mem_bytes(day.window.rss_peak));
            let title = format!(
                "{pct:.1} % of a core over {:.1} h at the tip · peak memory {peak}",
                day.hours
            );
            titled(format!("{pct:.1} %"), pct, title)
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
            let written = bytes(tip.written_per_block);
            let title = format!("{written} written per block at the tip in 24 h");
            titled(written, num(tip.written_per_block), title)
        },
    ),
    ("Data", "Its data per block", Best::SameMode, |f| {
        let d = f.doc?;
        let per = d.efficiency?.data_per_block?;
        let mode = if d.pruned { "pruned" } else { "archive" };
        let title = format!("{} of data per block · {mode}", bytes(per));
        titled(bytes(per), num(per), title)
    }),
    (
        "Restarts",
        "Automatic restarts since Zeal started",
        Best::Lowest,
        |f| {
            let restarts = f.doc?.restarts;
            let title = format!("{restarts} automatic restarts since Zeal started");
            titled(restarts.to_string(), f64::from(restarts), title)
        },
    ),
];

/// The peer columns, each cell the figure alone, as the efficiency ones.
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
            let title = "Mean of the successful handshakes in 24 h.".to_owned();
            tcp(format!("{} ms", thousands(ms)), num(ms), title, f.v2)
        },
    ),
    ("Ping RTT", "Median ping round trip", Best::No, |f| {
        let set = f.doc?.peer_set?;
        let [p50, p90] = set.rtt_ms?;
        let title = format!(
            "p50 {p50} ms · p90 {p90} ms · {} pings waiting over 10 s",
            set.ping_stalled
        );
        titled(format!("{p50} ms"), f64::from(p50), title)
    }),
    (
        "Per peer at tip",
        "Bytes per peer·minute at the tip in 24 h",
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
            let title = format!(
                "{bytes} and {cpu} CPU-ms per peer·minute at the tip · {peers:.1} peers on average"
            );
            titled(bytes, net, title)
        },
    ),
    ("Open files", "Open now, of its soft limit", Best::No, |f| {
        let now = f.doc?.now?;
        let fds = now.fds?;
        let limit = now.fd_limit.map_or_else(String::new, |l| {
            format!(" of a soft limit of {}", thousands(l))
        });
        let title = format!("{} open{limit}", thousands(fds));
        titled(thousands(fds), f64::from(fds), title)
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
            let sync_time = &mut row.cells[0].0.title;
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

/// The network's nodes compared by efficiency or by their peers, a column at a time sortable,
/// from `doc`: the Compare page's first section.
#[component]
pub fn NodeTable(doc: RwSignal<Option<StatusDoc>>) -> impl IntoView {
    let state = AppState::get();
    let group = state.compare_group;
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
        (Group::Efficiency, "Costs", ""),
        (Group::Peers, "Peers", ""),
    ];
    let pick = Callback::new(move |picked| {
        group.set(picked);
        sort.set(None);
    });
    view! {
        <section class="card overview-table overview-wide" aria-labelledby="compare-efficiency">
            <h3 id="compare-efficiency">"Efficiency"</h3>
            <div class="radio-row" role="radiogroup" aria-label="Columns">
                <RadioChoice name="compare-group" options selected=Signal::derive(move || Some(group.get())) on_select=pick />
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
            <p class="muted">"The lowest figure is bold, among syncs from height 0 and within one storage mode. Point at a figure for what it counts."</p>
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
            ["50.0 CPU-s", "250.0 kB", "100.0 kB"]
        );
        assert_eq!(texts(&rows[1])[6], "100.0 kB", "the figure alone");
        assert_eq!(
            rows[1].cells[6].0.title,
            "100.0 kB of data per block · pruned"
        );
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
        let title = |row: &Row| row.cells[0].0.title.clone();
        assert!(title(&rows[0]).ends_with("+1.0 cores from your other nodes · +0.5 elsewhere"));
        doc.nodes[1]
            .sync
            .as_mut()
            .expect("the mock's")
            .elsewhere_cores = Some(1.4);
        assert!(
            !title(&super::rows(Group::Efficiency, &facts(&doc))[0]).contains("different load")
        );
        doc.nodes[1]
            .sync
            .as_mut()
            .expect("the mock's")
            .elsewhere_cores = Some(2.0);
        let rows = super::rows(Group::Efficiency, &facts(&doc));
        assert!(
            rows.iter()
                .all(|row| title(row).ends_with("synced under different load"))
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
        assert_eq!(texts(&rows[0])[0], "1 h");
        assert_eq!(
            rows[0].cells[0].0.title,
            "Still syncing: 1 h since its first start"
        );
        assert_eq!(rows[0].cells[0].0.key, Some(3_600.0));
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
            ["2.5/h", "180 ms", "95 ms", "520.8 kB", "412"]
        );
        assert_eq!(
            peers[0].cells[3].0.title,
            "520.8 kB and 3,750 CPU-ms per peer·minute at the tip · 8.0 peers on average"
        );
        assert_eq!(
            peers[0].cells[4].0.title,
            "412 open of a soft limit of 16,384"
        );
        assert!(
            peers[0].cells[0]
                .0
                .title
                .ends_with("3 QUIC (P2P v2) connections are not counted here.")
        );
        assert_eq!(texts(&peers[1])[4], "310");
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
}
