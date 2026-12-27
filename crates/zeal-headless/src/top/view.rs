//! `top`'s screen, drawn from a [`Snapshot`] and the [`State`] alone, so the tests render it
//! on ratatui's `TestBackend`. Every text a node, an alert or the system wrote goes through
//! [`clean`]. Without colours the selection still reads: reversed, and marked `>`.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use launcher_core::clock::rfc3339;
use launcher_types::{
    LogLine, Network, NodeId, NodeInfo, NodeProgram,
    alerts::{about, kind_label, open, rest},
    at_tip_behind,
    format::{NowFigures, bytes, cores, cores_number, mem_bytes, per_sec},
    herd::HerdState,
    status::{NodeStatus, StatusDoc},
    thousands,
    web::Role,
};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Paragraph, Row, Table, Widget, Wrap},
};

use super::{
    keys::{Mode, State, shown},
    source::{LOCAL, Snapshot},
};

/// The age past which the header says the document is old.
const STALE: Duration = Duration::from_secs(15);
/// How long the footer shows how the last action ended.
const SAID: Duration = Duration::from_secs(10);
/// The table's width: its columns and the spaces between them.
pub const MIN_WIDTH: u16 = 80;
/// The problems strip's most rows.
const PROBLEM_ROWS: usize = 2;
/// The Now table's columns, which fit 80 columns with the spaces between them.
const HEADERS: [&str; 8] = [
    "Node", "Sync", "Peers", "CPU", "Memory", "Chain", "Disk I/O", "Network",
];
const WIDTHS: [Constraint; 8] = [
    Constraint::Min(10),
    Constraint::Length(14),
    Constraint::Length(5),
    Constraint::Length(5),
    Constraint::Length(9),
    Constraint::Length(10),
    Constraint::Length(10),
    Constraint::Length(10),
];

/// `text` with every control character as `?`, so a name or an alert cannot move the cursor or
/// send the terminal an escape sequence.
pub fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Draws the whole screen.
pub fn draw(frame: &mut Frame, snap: &Snapshot, state: &State, colors: bool) {
    let area = frame.area();
    render(area, frame.buffer_mut(), snap, state, colors, true);
}

/// The rows `render` needs at `width` without the footer: `--once`'s height.
pub fn height(snap: &Snapshot, state: &State, width: u16) -> u16 {
    let (lines, rows) = (
        problem_lines(snap, state, width).len(),
        rows(snap, state).len(),
    );
    // The header, the strip, a blank line, the table's header and rows, and Zeal's line.
    u16::try_from(lines + rows + 4).unwrap_or(u16::MAX)
}

/// Renders the screen into `buf`, with the keys' line at the bottom when `footer`.
pub fn render(
    area: Rect,
    buf: &mut Buffer,
    snap: &Snapshot,
    state: &State,
    colors: bool,
    footer: bool,
) {
    if let Mode::Detail(id) = state.mode.under()
        && let Some(doc) = &snap.doc
        && let Some(node) = doc.nodes.iter().find(|node| &node.id == id)
    {
        let [head, body, keys] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(u16::from(footer)),
        ])
        .areas(area);
        Line::from(header_line(snap, state, area.width))
            .style(Style::new().add_modifier(Modifier::BOLD))
            .render(head, buf);
        let info = snap.infos.iter().find(|info| &info.id == id);
        let logs = snap.logs.as_ref().filter(|(of, _)| of == id);
        let logs = logs.map(|(_, lines)| lines.as_slice());
        detail(body, buf, node, info, logs, snap.label == LOCAL);
        Line::from(footer_line(snap, state, true)).render(keys, buf);
        return;
    }
    let paint = |color: Color| {
        if colors {
            Style::new().fg(color)
        } else {
            Style::new()
        }
    };
    let need = height(snap, state, area.width.max(MIN_WIDTH)).saturating_add(u16::from(footer));
    if area.width < MIN_WIDTH || area.height < need {
        // A clipped cell would read as a value: "tes/s", or nodes missing.
        let (width, height) = (area.width, area.height);
        let text =
            format!("Too small: {width}x{height}; the table needs {MIN_WIDTH}x{need}. q quits");
        Paragraph::new(text)
            .wrap(Wrap { trim: true })
            .render(area, buf);
        return;
    }
    let problems = problem_lines(snap, state, area.width);
    let rows = rows(snap, state);
    let rows_height = u16::try_from(rows.len() + 1).unwrap_or(u16::MAX);
    let [head, strip, _, table, zeal, _, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(u16::try_from(problems.len()).unwrap_or(u16::MAX)),
        Constraint::Length(1),
        Constraint::Length(rows_height),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(u16::from(footer)),
    ])
    .areas(area);
    Line::from(header_line(snap, state, area.width))
        .style(Style::new().add_modifier(Modifier::BOLD))
        .render(head, buf);
    let calm = snap.doc.is_some() && problems == ["No problems"];
    let strip_style = paint(if calm { Color::Green } else { Color::Yellow });
    Paragraph::new(problems.into_iter().map(Line::from).collect::<Vec<_>>())
        .style(strip_style)
        .render(strip, buf);
    let count = rows.len();
    let rows = rows.into_iter().enumerate().map(|(at, (cells, failed))| {
        let total = at + 1 == count;
        let cells = cells.into_iter().enumerate().map(|(column, text)| {
            let line = Line::from(text);
            match column {
                0 | 1 => line,
                _ => line.alignment(Alignment::Right),
            }
        });
        let style = match (at == state.selected && !total, failed, total) {
            (true, ..) => Style::new().add_modifier(Modifier::REVERSED),
            (_, _, true) => Style::new().add_modifier(Modifier::BOLD),
            (_, true, _) => paint(Color::Red),
            _ => Style::new(),
        };
        Row::new(cells).style(style)
    });
    let header = Row::new(HEADERS).style(Style::new().add_modifier(Modifier::BOLD));
    Table::new(rows, WIDTHS)
        .header(header)
        .column_spacing(1)
        .render(table, buf);
    if let Some(doc) = &snap.doc {
        Line::from(zeal_line(doc)).render(zeal, buf);
    }
    Line::from(footer_line(snap, state, false)).render(keys, buf);
}

/// A node's detail in `area`: what it is, its state, sync, peers, ports and folder, then as
/// many of `logs`' newest lines as fit; the local source has none and says where they are.
pub fn detail(
    area: Rect,
    buf: &mut Buffer,
    node: &NodeStatus,
    info: Option<&NodeInfo>,
    logs: Option<&[LogLine]>,
    local: bool,
) {
    let unknown = || "—".to_string();
    let number = |value: Option<u64>| value.map_or_else(unknown, thousands);
    let program = &node.program;
    let mut from = match &program.program {
        NodeProgram::Bundled => "bundled".into(),
        NodeProgram::BundledBeta => "bundled beta".into(),
        NodeProgram::BundledNightly => "bundled nightly".into(),
        NodeProgram::Release { tag } => format!("release {}", clean(tag)),
        NodeProgram::File { path } => format!("file {}", clean(path)),
    };
    if let Some(verified) = &program.verified {
        from.push_str(&format!(", verified by {}", clean(verified)));
    }
    let mut state = format!("State: {}", clean(&node.state));
    if let Some(up) = node.uptime_secs {
        state.push_str(&format!(" · up {}", rough(up)));
    }
    state.push_str(&format!(" · {} restarts", node.restarts));
    if let Some(kind) = node.rpc_error {
        let kind = serde_json::to_string(&kind).unwrap_or_default();
        state.push_str(&format!(
            " · RPC not answering: {}",
            clean(kind.trim_matches('"'))
        ));
    }
    let rate = node.now.and_then(|now| now.blocks_per_min);
    let synced = node.sync.as_ref().and_then(|sync| sync.synced_at);
    let peers = match (node.peer_set.as_ref(), node.peers) {
        (Some(set), _) => format!("{} in · {} out", set.inbound, set.outbound),
        (None, peers) => number(peers.map(u64::from)),
    };
    let ports = info.map_or_else(unknown, |info| {
        let ports = info.ports.iter();
        let ports = ports.map(|port| format!("{} {}", port.role.label().to_lowercase(), port.port));
        ports.collect::<Vec<_>>().join(" · ")
    });
    let folder = info.map_or_else(unknown, |info| clean(&info.data_dir));
    let size = node.data_bytes.map_or_else(unknown, bytes);
    let mut lines = vec![
        Line::from(format!("{} ({})", clean(&node.name), node.id))
            .style(Style::new().add_modifier(Modifier::BOLD)),
        Line::from(format!(
            "{} {} · {from} · {}",
            node.kind.label(),
            node.version.as_deref().map_or_else(unknown, clean),
            node.network
        )),
        Line::from(state),
        Line::from(format!(
            "Sync: height {} · headers {} · behind {}",
            number(node.height),
            number(node.headers),
            number(node.behind)
        )),
        Line::from(format!(
            "      {} blocks/min · synced {}",
            rate.map_or_else(unknown, |rate| format!("{rate:.1}")),
            synced.map_or_else(|| "not yet".into(), utc)
        )),
        Line::from(format!("Peers: {peers}")),
        Line::from(format!("Ports: {ports}")),
        Line::from(format!("Data: {folder} · {size}")),
        Line::from(""),
    ];
    let room = usize::from(area.height).saturating_sub(lines.len());
    match logs {
        _ if local => lines.push(Line::from(
            "Logs: not in the status document; use --url or journalctl -u zeal-headless",
        )),
        None => lines.push(Line::from("Logs: loading")),
        Some([]) => lines.push(Line::from("Logs: none yet")),
        Some(logs) => lines.extend(logs[logs.len().saturating_sub(room)..].iter().map(|line| {
            if let Some(lost) = line.dropped {
                return Line::from(format!("… {lost} lines lost"));
            }
            let parts = [
                line.timestamp.as_deref().map(clean),
                line.level.map(|level| level.to_string()),
                Some(clean(&line.message)),
            ];
            Line::from(parts.into_iter().flatten().collect::<Vec<_>>().join(" "))
        })),
    }
    Paragraph::new(lines).render(area, buf);
}

/// `secs` roughly: `2 d 3 h`, `1 h 5 m`, `4 m`.
fn rough(secs: u64) -> String {
    let (days, hours, mins) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60);
    match (days, hours) {
        (0, 0) => format!("{mins} m"),
        (0, _) => format!("{hours} h {mins} m"),
        _ => format!("{days} d {hours} h"),
    }
}

/// Unix seconds as `2026-12-27 10:00:00 UTC`.
fn utc(secs: u64) -> String {
    let text = rfc3339(UNIX_EPOCH + Duration::from_secs(secs));
    format!("{} UTC", text.get(..19).unwrap_or(&text).replace('T', " "))
}

/// "name · local · Testnet · 1 running · 1 failed · agree on 3,160,000 · updated 2 s ago", or
/// "no answer since 10:00:00 UTC · name · local · …" first once it is [`STALE`]; Zeal's name,
/// then the herd, then the counts dropped while it is wider than `width`.
pub fn header_line(snap: &Snapshot, state: &State, width: u16) -> String {
    let Some(doc) = &snap.doc else {
        return format!("Zeal · {} · waiting for the status document", snap.label);
    };
    let network = shown(state, doc);
    let net = network.and_then(|network| doc.networks.iter().find(|n| n.network == network));
    let states = doc
        .nodes
        .iter()
        .filter(|node| Some(node.network) == network);
    let states: Vec<_> = states.map(|node| node.state.as_str()).collect();
    let age = snap.got_at.map(|at| at.elapsed());
    let (stale, age) = match age {
        Some(age) if age >= STALE => (true, format!("no answer since {}", clock(age))),
        Some(age) => (false, format!("updated {} s ago", age.as_secs())),
        None => (false, "not updated".into()),
    };
    // Name, label, network, counts, herd, age: the age first when stale.
    let mut parts = vec![
        Some(clean(&doc.zeal.name)),
        Some(snap.label.clone()),
        network.map(|network| network.to_string()),
        count_line(&states),
        net.and_then(|net| herd_words(net.herd, net.top.as_ref())),
        Some(age),
    ];
    let mut drops = [0, 4, 3];
    if stale {
        parts.rotate_right(1);
        drops = drops.map(|at| at + 1);
    }
    let join = |parts: &[Option<String>]| {
        let parts: Vec<_> = parts.iter().flatten().map(String::as_str).collect();
        parts.join(" · ")
    };
    for at in drops {
        if join(&parts).chars().count() <= usize::from(width) {
            break;
        }
        parts[at] = None;
    }
    join(&parts)
}

/// "2 running · 1 restarting · 1 failed · 1 stopped" from the nodes' states, each count only
/// when there are some: running counts the ones starting, stopped the ones stopping.
fn count_line(states: &[&str]) -> Option<String> {
    let count = |of: fn(&str) -> bool| states.iter().filter(|state| of(state)).count();
    let counts = [
        (count(|s| matches!(s, "starting" | "running")), "running"),
        (count(|s| s == "backoff"), "restarting"),
        (count(|s| s.starts_with("failed")), "failed"),
        (count(|s| matches!(s, "stopped" | "stopping")), "stopped"),
    ];
    let parts: Vec<_> = (counts.into_iter().filter(|(n, _)| *n > 0))
        .map(|(n, word)| format!("{n} {word}"))
        .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// The herd in a few words: "agree on 3,160,000" while the nodes agree; nothing without a herd
/// or while it checks.
fn herd_words(herd: HerdState, top: Option<&launcher_types::herd::BlockRef>) -> Option<String> {
    Some(match (herd, top) {
        (HerdState::Off | HerdState::Checking, _) => return None,
        (HerdState::Agreed, Some(top)) => format!("agree on {}", thousands(top.height)),
        (HerdState::Agreed, None) => "the nodes agree".into(),
        (HerdState::Single, _) => "one node checks the chain".into(),
        (HerdState::Degraded, _) => "not every node agrees".into(),
        (HerdState::Split, _) => "the nodes disagree".into(),
        (HerdState::Stalled, _) => "no new block".into(),
    })
}

/// The wall clock `age` ago, as HH:MM:SS in UTC.
fn clock(age: Duration) -> String {
    let at = SystemTime::now().checked_sub(age).unwrap_or(UNIX_EPOCH);
    let secs = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) % 86_400;
    format!(
        "{:02}:{:02}:{:02} UTC",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// What is wrong with `node`, cause first; `None` while it is healthy.
pub fn verdict(node: &NodeStatus) -> Option<String> {
    let state = node.state.as_str();
    Some(if state.starts_with("failed") {
        clean(state)
    } else if state == "backoff" {
        "restarting".into()
    } else if node.rpc_error.is_some() {
        "RPC not answering".into()
    } else if state == "running" && node.peers == Some(0) {
        "no peers".into()
    } else if node.stalled {
        "stalled".into()
    } else {
        return None;
    })
}

/// The problems of `network`: each node's verdict, the herd's, then the alerts still open.
pub fn problems(doc: &StatusDoc, network: Network) -> Vec<String> {
    let nodes = doc.nodes.iter().filter(|node| node.network == network);
    let verdicts = nodes.filter_map(|node| Some((node, verdict(node)?)));
    let mut out: Vec<_> = verdicts
        .map(|(node, verdict)| format!("{}: {verdict}", clean(&node.name)))
        .collect();
    if let Some(net) = doc.networks.iter().find(|net| net.network == network) {
        if net.herd == HerdState::Split || !net.splits.is_empty() {
            out.push(format!("{network}: chain split"));
        }
        if net.chain_stalled {
            out.push(format!("{network}: chain stalled"));
        }
        if net.herd == HerdState::Degraded {
            out.push(format!("{network}: degraded, not every node agrees"));
        }
    }
    let name = |id: &NodeId| match doc.nodes.iter().find(|node| &node.id == id) {
        Some(node) => clean(&node.name),
        None => id.to_string(),
    };
    for alert in open(&about(&doc.alerts, network)) {
        let label = kind_label(alert.kind).to_uppercase();
        let node = alert.node.as_ref().map(|id| format!(" {}", name(id)));
        out.push(format!(
            "{label}{}: {}",
            node.unwrap_or_default(),
            clean(rest(&alert))
        ));
    }
    out
}

/// The problems strip's lines at `width`: the fetch's error and the state's message first,
/// then [`problems`], packed side by side, at most [`PROBLEM_ROWS`], the last ending "+N more"
/// when some do not fit.
fn problem_lines(snap: &Snapshot, state: &State, width: u16) -> Vec<String> {
    let mut all: Vec<String> = snap.error.iter().map(|err| clean(err)).collect();
    all.extend(state.message.clone());
    if let Some(doc) = &snap.doc
        && let Some(network) = shown(state, doc)
    {
        all.extend(problems(doc, network));
    }
    if all.is_empty() {
        return vec!["No problems".into()];
    }
    let width = usize::from(width);
    let mut lines: Vec<String> = Vec::new();
    for (at, item) in all.iter().enumerate() {
        let more = format!(" · +{} more", all.len() - at);
        let full = lines.len() == PROBLEM_ROWS;
        match lines.last_mut() {
            Some(line) if line.chars().count() + 3 + item.chars().count() <= width => {
                line.push_str(" · ");
                line.push_str(item);
            }
            Some(line) if full => {
                let keep = width.saturating_sub(more.chars().count());
                if line.chars().count() > keep {
                    *line = line.chars().take(keep).collect();
                }
                line.push_str(&more);
                break;
            }
            _ => lines.push(item.clone()),
        }
    }
    lines
}

/// The node is running, so its figures are now.
fn live(node: &NodeStatus) -> bool {
    matches!(node.state.as_str(), "running" | "starting" | "stopping")
}

/// The Sync column: "3,160,000 tip" at the tip, "2,950,000 94%" on the way, else its state.
fn sync(node: &NodeStatus) -> String {
    let word = || match node.state.split(':').next().unwrap_or_default() {
        "backoff" => "restarting".into(),
        word => clean(word),
    };
    match (live(node), node.height, node.behind) {
        (true, Some(height), Some(behind)) if at_tip_behind(height, behind) => {
            format!("{} tip", thousands(height))
        }
        (true, Some(height), Some(behind)) => {
            let pct = u128::from(height) * 100 / (u128::from(height) + u128::from(behind));
            format!("{} {pct}%", thousands(height))
        }
        (true, Some(height), None) => thousands(height),
        _ => word(),
    }
}

/// The table's rows for the shown network, each with whether it failed, then the Total row:
/// its nodes and Zeal.
pub fn rows(snap: &Snapshot, state: &State) -> Vec<([String; 8], bool)> {
    let Some(doc) = &snap.doc else {
        return Vec::new();
    };
    let Some(network) = shown(state, doc) else {
        return Vec::new();
    };
    let mut figures = vec![NowFigures::zeal(&doc.zeal)];
    let nodes = doc.nodes.iter().filter(|node| node.network == network);
    let mut rows: Vec<_> = (nodes.enumerate())
        .map(|(at, node)| {
            let now = NowFigures::of(Some(node), live(node));
            figures.push(now);
            let marker = if at == state.selected { "> " } else { "  " };
            let name = format!("{marker}{}", clean(&node.name));
            let peers = node.peers.map_or_else(|| "—".into(), |p| p.to_string());
            (
                cells(name, sync(node), peers, now),
                node.state.starts_with("failed"),
            )
        })
        .collect();
    let total = NowFigures::total(figures);
    rows.push((
        cells("  Total".into(), String::new(), String::new(), total),
        false,
    ));
    rows
}

/// A row's cells, with CPU as a bare number of cores and rates in [`rate`]'s short form.
fn cells(name: String, sync: String, peers: String, now: NowFigures) -> [String; 8] {
    let [_, memory, chain, ..] = now.cells();
    let cpu = now.cpu.map_or_else(|| "—".into(), cores_number);
    [
        name,
        sync,
        peers,
        cpu,
        memory,
        chain,
        rate(now.disk),
        rate(now.net),
    ]
}

/// [`per_sec`] in at most 10 characters, a column's width: `663 B/s` below 1 kB/s, where it
/// says `663 bytes/s`, which a right-aligned cell would cut to `63 bytes/s`.
pub fn rate(value: Option<u64>) -> String {
    match value {
        Some(value) if value < 1_000 => format!("{value} B/s"),
        value => per_sec(value),
    }
}

/// "Zeal: 0.05 cores · 61 MiB · writes 2.1 kB/s".
fn zeal_line(doc: &StatusDoc) -> String {
    let zeal = &doc.zeal;
    let cpu = zeal.cpu_cores.map_or_else(|| "—".into(), cores);
    let rss = zeal.rss.map_or_else(|| "—".into(), mem_bytes);
    format!("Zeal: {cpu} · {rss} · writes {}", per_sec(zeal.written_bps))
}

/// The footer: the question, else what the last key did not do, else how the last action ended
/// for [`SAID`], else the keys, with `s`, `x` and `R` only for an admin.
pub fn footer_line(snap: &Snapshot, state: &State, detail: bool) -> String {
    if let Mode::Confirm(action, id, _) = &state.mode {
        let doc = snap.doc.as_deref();
        let node = doc.and_then(|doc| doc.nodes.iter().find(|node| &node.id == id));
        let name = node.map_or_else(|| id.to_string(), |node| clean(&node.name));
        return format!(
            "{} {name}? y to confirm, any other key cancels",
            action.verb()
        );
    }
    if let Some(note) = &state.note {
        return clean(note);
    }
    if let Some((said, at)) = &snap.said
        && at.elapsed() < SAID
    {
        return clean(said);
    }
    let keys = if detail {
        "Esc back · q quit · r refresh"
    } else {
        "q quit · ↑/↓ select · n network · r refresh"
    };
    let acts = if snap.role == Some(Role::Admin) {
        "s start · x stop · R restart"
    } else {
        "read-only"
    };
    format!("{keys} · {acts}")
}
