//! `top`'s screen rendered on ratatui's `TestBackend` from fixed status documents, its keys as
//! pure functions, and its address.

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use launcher_core::http::DEFAULT_ADDR;
use launcher_types::{
    Network, NodeId, NodeInfo, NodePort, NodeProgram, PortRole, status::StatusDoc,
};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    style::{Color, Modifier},
};

use super::{
    keys::{Effect, Mode, State, on_key, settle},
    source::{Ask, Snapshot},
    status_addr, view,
};

/// A Testnet zebrad at the tip with 8 peers and a Zakura failed on its port; one STALLED open,
/// a DISK LOW closed by its DISK OK; the herd agrees.
const TWO_NODES: &str = include_str!("fixtures/two-nodes.json");
/// A syncing Mainnet zebrad, another restarting, and a stopped Testnet one.
const MAINNET: &str = include_str!("fixtures/mainnet.json");

fn snap(json: &str) -> Snapshot {
    let doc: StatusDoc = serde_json::from_str(json).expect("the fixture is a status document");
    Snapshot {
        doc: Some(Arc::new(doc)),
        label: "local".into(),
        got_at: Some(Instant::now()),
        ..Snapshot::default()
    }
}

fn screen(snap: &Snapshot, state: &State, colors: bool, size: (u16, u16)) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(size.0, size.1)).expect("a test terminal");
    terminal
        .draw(|frame| view::draw(frame, snap, state, colors))
        .expect("drawn");
    terminal.backend().buffer().clone()
}

fn lines(buf: &Buffer) -> Vec<String> {
    let area = buf.area;
    (0..area.height)
        .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
        .collect()
}

fn find<'a>(lines: &'a [String], text: &str) -> &'a str {
    let found = lines.iter().find(|line| line.contains(text));
    found.unwrap_or_else(|| panic!("no line has {text:?}:\n{}", lines.join("\n")))
}

#[test]
fn the_screen_fits_80_by_24() {
    let buf = screen(&snap(TWO_NODES), &State::default(), true, (80, 24));
    let lines = lines(&buf);
    assert!(lines[0].contains("1 running · 1 failed"), "{}", lines[0]);
    assert!(lines[0].contains("agree on 3,160,000"), "{}", lines[0]);
    assert!(lines[0].contains("updated 0 s ago"), "{}", lines[0]);
    let strip = lines[1..3].join("\n");
    assert!(
        strip.contains("Zakura · Testnet: failed:port_in_use"),
        "{strip}"
    );
    assert!(
        strip.contains("STALLED Zakura · Testnet: failed at 3,100,000"),
        "{strip}"
    );
    assert!(!lines.join("\n").contains("DISK"), "DISK LOW is closed");
    let header = find(&lines, "Node");
    for title in [
        "Node", "Sync", "Peers", "CPU", "Memory", "Chain", "Disk I/O", "Network",
    ] {
        assert!(header.contains(title), "{title} in {header:?}");
    }
    assert!(find(&lines, "> Zebra").contains("3,160,000 tip"));
    // Zebra's 1.25 cores, 1 GiB, 25 GB, 3 kB/s of I/O and 4 kB/s of traffic, Zakura's 4 GB,
    // and Zeal's 0.05 cores, 64 MB and 2.1 kB/s of writes.
    let total: Vec<_> = find(&lines, "Total").split_whitespace().collect();
    assert_eq!(
        total,
        [
            "Total", "1.3", "1.1", "GiB", "29.0", "GB", "5.1", "kB/s", "4.0", "kB/s"
        ]
    );
    assert!(find(&lines, "Zeal:").contains("Zeal: 0.05 cores · 61 MiB · writes 2.1 kB/s"));
    assert!(lines[23].starts_with("q quit"), "{}", lines[23]);
    assert!(lines[23].contains("read-only"));
}

#[test]
fn a_wide_screen_shows_the_names_whole() {
    let lines = lines(&screen(&snap(MAINNET), &State::default(), true, (120, 40)));
    assert!(lines[0].starts_with("zeal-example · local · Mainnet · 1 running · 1 restarting"));
    assert!(!lines[0].contains("agree"), "no herd words while it is off");
    assert!(find(&lines, "> Zebra · Mainnet").contains("2,950,000 94%"));
    let row = lines.iter().find(|line| line.starts_with("  Zebra 7"));
    assert!(row.expect("Zebra 7's row").contains("restarting"));
    assert!(
        lines[1].contains("Zebra 7 · Mainnet: restarting"),
        "{}",
        lines[1]
    );
    assert!(
        !lines.join("\n").contains("Testnet"),
        "Mainnet's nodes only"
    );
}

#[test]
fn no_color_keeps_the_selection_reversed() {
    let buf = screen(&snap(TWO_NODES), &State::default(), false, (80, 24));
    assert!(buf.content.iter().all(|cell| cell.fg == Color::Reset));
    let y = lines(&buf).iter().position(|line| line.contains("> Zebra"));
    let y = u16::try_from(y.expect("the selected row")).expect("on the screen");
    assert!(buf[(0, y)].modifier.contains(Modifier::REVERSED));
    assert!(buf[(40, y)].modifier.contains(Modifier::REVERSED));
}

#[test]
fn an_old_document_says_so() {
    let mut old = snap(TWO_NODES);
    old.got_at = Instant::now().checked_sub(Duration::from_secs(20));
    old.error = Some("no answer from http://127.0.0.1:9900/status: refused".into());
    let lines = lines(&screen(&old, &State::default(), true, (80, 24)));
    assert!(lines[0].contains("no answer since "), "{}", lines[0]);
    assert!(lines[1].starts_with("no answer from"), "{}", lines[1]);
    assert!(
        find(&lines, "Zebra").contains("3,160,000 tip"),
        "the last document stays"
    );
}

#[test]
fn many_problems_end_with_more() {
    let mut doc: StatusDoc = serde_json::from_str(TWO_NODES).expect("a status document");
    let failed = doc.nodes[1].clone();
    for at in 0..10 {
        let mut node = failed.clone();
        node.name = format!("Zakura {at} · Testnet");
        doc.nodes.push(node);
    }
    let snap = Snapshot {
        doc: Some(Arc::new(doc)),
        ..snap(TWO_NODES)
    };
    let lines = lines(&screen(&snap, &State::default(), true, (80, 24)));
    assert!(lines[2].trim_end().ends_with("more"), "{}", lines[2]);
    assert!(lines[3].trim().is_empty(), "two rows at most");
}

#[test]
fn clean_replaces_control_characters() {
    assert_eq!(view::clean("a\u{1b}[2Jb\n\u{7}"), "a?[2Jb??");
    assert_eq!(view::clean("Zebra · Testnet"), "Zebra · Testnet");
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn keys() {
    let ids: Vec<_> = ["a", "b", "c"]
        .map(|id| NodeId::new(id).expect("an id"))
        .into();
    let networks = [Network::Mainnet, Network::Testnet];
    let mut state = State::default();
    let press = |state: &mut State, code| on_key(state, key(code), &ids, &networks);
    assert_eq!(press(&mut state, KeyCode::Char('q')), Some(Effect::Quit));
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(
        on_key(&mut state, ctrl_c, &ids, &networks),
        Some(Effect::Quit)
    );
    assert_eq!(press(&mut state, KeyCode::Up), None);
    assert_eq!(state.selected, 0);
    for _ in 0..5 {
        press(&mut state, KeyCode::Down);
    }
    assert_eq!(state.selected, 2);
    press(&mut state, KeyCode::Char('k'));
    assert_eq!(state.selected, 1);
    press(&mut state, KeyCode::Char('n'));
    assert_eq!((state.network, state.selected), (Some(Network::Testnet), 0));
    press(&mut state, KeyCode::Char('j'));
    press(&mut state, KeyCode::Char('n'));
    assert_eq!((state.network, state.selected), (Some(Network::Mainnet), 0));
    assert_eq!(
        press(&mut state, KeyCode::Char('r')),
        Some(Effect::Ask(Ask::Refresh))
    );
}

#[test]
fn n_shows_the_next_network() {
    let doc = snap(MAINNET);
    let mut state = State::default();
    let networks = super::keys::networks(doc.doc.as_deref());
    on_key(&mut state, key(KeyCode::Char('n')), &[], &networks);
    let lines = lines(&screen(&doc, &state, true, (80, 24)));
    assert!(lines[0].contains("Testnet · 1 stopped"), "{}", lines[0]);
    assert!(find(&lines, "> Zebra").contains("stopped"));
}

#[test]
fn the_status_address() {
    let addr = |text: &str| text.parse::<SocketAddr>().expect("an address");
    let saved = Some(addr("127.0.0.1:9800"));
    assert_eq!(
        status_addr(Some(Some(addr("127.0.0.1:9700"))), saved),
        Ok(addr("127.0.0.1:9700"))
    );
    assert!(status_addr(Some(None), saved).is_err());
    assert_eq!(status_addr(None, saved), Ok(addr("127.0.0.1:9800")));
    assert_eq!(status_addr(None, None), Ok(DEFAULT_ADDR));
    assert_eq!(
        status_addr(Some(Some(addr("0.0.0.0:9900"))), None),
        Ok(addr("127.0.0.1:9900"))
    );
    assert_eq!(
        status_addr(None, Some(addr("[::]:9901"))),
        Ok(addr("[::1]:9901"))
    );
}

#[test]
fn a_token_is_never_an_argument() {
    let args = |list: &[&str]| list.iter().map(Into::into).collect::<Vec<_>>();
    let err = super::parse(&args(&["--token", "zeal_a_x"])).expect_err("refused");
    assert!(err.contains("ZEAL_TOKEN"), "{err}");
    assert!(super::parse(&args(&["--token=zeal_a_x"])).is_err());
    let parsed = super::parse(&args(&["--once", "--config", "/etc/zeal/headless.toml"]));
    assert_eq!(parsed, Ok((Some("/etc/zeal/headless.toml".into()), true)));
}

#[test]
fn once_prints_plain_text() {
    let text = super::plain(&snap(TWO_NODES), &State::default(), 100);
    let lines: Vec<_> = text.lines().collect();
    assert!(lines[0].starts_with("zeal-example · local · Testnet"));
    assert!(lines.iter().all(|line| line == &line.trim_end()));
    assert_eq!(
        lines.last(),
        Some(&"Zeal: 0.05 cores · 61 MiB · writes 2.1 kB/s")
    );
}

fn id(text: &str) -> NodeId {
    NodeId::new(text).expect("an id")
}

/// The fixture's Zebra as `launcher.json` would list it.
fn zebra_info() -> NodeInfo {
    let port = |role, port| NodePort { role, port };
    NodeInfo {
        id: id("zebrad-testnet"),
        name: "Zebra · Testnet".into(),
        kind: launcher_types::NodeKind::Zebrad,
        network: Network::Testnet,
        data_dir: "/var/lib/zeal/nodes/zebrad-testnet".into(),
        own_folder: None,
        ports: vec![
            port(PortRole::P2p, 18233),
            port(PortRole::Rpc, 18232),
            port(PortRole::Metrics, 9999),
        ],
        program: NodeProgram::Release {
            tag: "v7.3.0".into(),
        },
        autostart: true,
        stop_grace_secs: 30,
    }
}

#[test]
fn the_detail_fits_80_by_24() {
    let mut snap = snap(TWO_NODES);
    snap.infos = Arc::new(vec![zebra_info()]);
    let state = State {
        mode: Mode::Detail(id("zebrad-testnet")),
        ..State::default()
    };
    let lines = lines(&screen(&snap, &state, false, (80, 24)));
    assert!(lines[0].contains("1 running · 1 failed"), "{}", lines[0]);
    assert!(lines[1].starts_with("Zebra · Testnet (zebrad-testnet)"));
    assert!(find(&lines, "release v7.3.0").starts_with("Zebra 7.3.0"));
    assert!(find(&lines, "State:").contains("running · up 1 h 0 m · 0 restarts"));
    assert!(find(&lines, "Sync:").contains("height 3,160,000 · headers 3,160,000 · behind 0"));
    assert!(find(&lines, "Peers:").contains("8"));
    assert_eq!(
        find(&lines, "Ports:").trim_end(),
        "Ports: p2p 18233 · rpc 18232 · metrics 9999"
    );
    assert_eq!(
        find(&lines, "Data:").trim_end(),
        "Data: /var/lib/zeal/nodes/zebrad-testnet · 25.0 GB"
    );
    assert!(find(&lines, "Logs:").contains("journalctl -u zeal-headless"));
    assert!(lines[23].starts_with("Esc back"), "{}", lines[23]);
    assert!(
        !lines.join("\n").contains("Total"),
        "no table under the detail"
    );
}

#[test]
fn the_detail_without_infos_or_logs() {
    let mut snap = snap(TWO_NODES);
    snap.label = "viewer".into();
    let state = State {
        mode: Mode::Detail(id("zebrad-testnet")),
        ..State::default()
    };
    let lines = lines(&screen(&snap, &state, true, (80, 24)));
    assert_eq!(find(&lines, "Ports:").trim_end(), "Ports: —");
    assert!(find(&lines, "Data:").starts_with("Data: — · 25.0 GB"));
    assert_eq!(find(&lines, "Logs:").trim_end(), "Logs: loading");
}

#[test]
fn the_detail_shows_the_newest_log_lines_that_fit() {
    let mut snap = snap(TWO_NODES);
    snap.label = "admin".into();
    let line = |seq: u64| launcher_types::LogLine {
        seq,
        stream: launcher_types::LogStream::Stdout,
        timestamp: Some("2026-12-27T10:00:00Z".into()),
        level: Some(launcher_types::LogLevel::Info),
        spans: None,
        target: None,
        message: format!("line {seq}\u{1b}[2J"),
        dropped: None,
        event: None,
    };
    snap.logs = Some((id("zebrad-testnet"), (0..100).map(line).collect()));
    let state = State {
        mode: Mode::Detail(id("zebrad-testnet")),
        ..State::default()
    };
    let lines = lines(&screen(&snap, &state, true, (80, 24)));
    assert_eq!(
        lines[22].trim_end(),
        "2026-12-27T10:00:00Z INFO line 99?[2J"
    );
    assert!(
        !lines.join("\n").contains("line 80 "),
        "older lines do not fit"
    );
}

#[test]
fn enter_opens_the_detail_and_esc_closes_it() {
    let ids = [id("a"), id("b")];
    let mut state = State::default();
    let press = |state: &mut State, code| on_key(state, key(code), &ids, &[]);
    press(&mut state, KeyCode::Down);
    assert_eq!(
        press(&mut state, KeyCode::Enter),
        Some(Effect::Ask(Ask::Focus(Some(id("b")))))
    );
    assert_eq!(state.mode, Mode::Detail(id("b")));
    assert_eq!(
        press(&mut state, KeyCode::Down),
        None,
        "no selection in the detail"
    );
    assert_eq!(state.selected, 1);
    for back in [KeyCode::Esc, KeyCode::Enter, KeyCode::Backspace] {
        state.mode = Mode::Detail(id("b"));
        assert_eq!(press(&mut state, back), Some(Effect::Ask(Ask::Focus(None))));
        assert_eq!(state.mode, Mode::Table);
    }
    state.mode = Mode::Detail(id("b"));
    assert_eq!(press(&mut state, KeyCode::Char('q')), Some(Effect::Quit));
    assert_eq!(
        on_key(&mut State::default(), key(KeyCode::Enter), &[], &[]),
        None,
        "no row, no detail"
    );
}

#[test]
fn a_node_gone_from_the_document_returns_to_the_table() {
    let doc: StatusDoc = serde_json::from_str(TWO_NODES).expect("a status document");
    let mut state = State {
        mode: Mode::Detail(id("zebrad-testnet")),
        ..State::default()
    };
    assert_eq!(settle(&mut state, Some(&doc)), None);
    assert_eq!(settle(&mut state, None), None, "no document keeps it");
    state.mode = Mode::Detail(id("gone"));
    assert_eq!(settle(&mut state, Some(&doc)), Some(Ask::Focus(None)));
    assert_eq!(state.mode, Mode::Table);
}

#[test]
fn the_local_infos_come_from_launcher_json() {
    let dir = tempfile::tempdir().expect("a temp folder");
    assert!(
        super::source::infos(dir.path()).is_empty(),
        "no launcher.json"
    );
    let mut node = launcher_core::nodes::NodeSpec::first(Network::Testnet);
    node.data_dir = Some(dir.path().join("chain").display().to_string());
    let mut file =
        serde_json::to_value(launcher_types::Settings::default()).expect("settings as JSON");
    file["nodes"] = serde_json::json!([node]);
    let json = serde_json::to_vec(&file).expect("JSON");
    std::fs::write(dir.path().join("launcher.json"), json).expect("written");
    let infos = super::source::infos(dir.path());
    assert_eq!(infos.len(), 1, "{infos:?}");
    assert_eq!(infos[0].id, node.id);
    assert_eq!(infos[0].ports, node.ports);
    std::fs::write(dir.path().join("launcher.json"), "{").expect("written");
    assert!(super::source::infos(dir.path()).is_empty(), "unreadable");
}
