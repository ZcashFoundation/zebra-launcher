//! `top`'s screen rendered on ratatui's `TestBackend` from fixed status documents, its keys as
//! pure functions, and its address.

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use launcher_core::http::DEFAULT_ADDR;
use launcher_types::{
    LogLine, LogStream, Network, NodeId, NodeInfo, NodePort, NodeProgram, PortRole,
    status::StatusDoc, web::Role,
};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    style::{Color, Modifier},
};
use serde_json::json;

use super::{
    keys::{Action, Effect, Mode, READ_ONLY, State, VIEWER, on_key, settle},
    source::{Ask, LOG_LINES, Logs, Remote, Snapshot, cookie_of},
    status_addr, token_of, url_of, view,
};
use crate::web::tests::{serve_tokens, token};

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
fn small_rates_fit_their_cells() {
    assert_eq!(view::rate(Some(663)), "663 B/s");
    assert_eq!(view::rate(Some(999)), "999 B/s");
    assert_eq!(view::rate(Some(949_000)), "949.0 kB/s");
    assert_eq!(view::rate(None), "—");
    let mut doc: StatusDoc = serde_json::from_str(TWO_NODES).expect("a status document");
    doc.zeal.written_bps = Some(663);
    if let Some(now) = doc.nodes[0].now.as_mut() {
        (now.read_bps, now.write_bps) = (Some(0), Some(0));
        (now.net_in_bps, now.net_out_bps) = (Some(0), Some(999));
    }
    let snap = Snapshot {
        doc: Some(Arc::new(doc)),
        ..snap(TWO_NODES)
    };
    let lines = lines(&screen(&snap, &State::default(), false, (80, 24)));
    let total = find(&lines, "Total");
    assert!(total.ends_with("  663 B/s    999 B/s"), "{total}");
}

#[test]
fn a_small_terminal_says_so_instead_of_clipping() {
    for size in [(60, 15), (30, 6), (80, 8)] {
        let lines = lines(&screen(&snap(TWO_NODES), &State::default(), false, size));
        let text = lines.join(" ");
        assert!(text.starts_with("Too small: "), "{size:?}: {text}");
        assert!(
            !text.contains("Zebra"),
            "{size:?}: no fragments of the table"
        );
    }
    let lines = lines(&screen(
        &snap(TWO_NODES),
        &State::default(),
        false,
        (60, 15),
    ));
    assert_eq!(
        lines[0].trim_end(),
        "Too small: 60x15; the table needs 80x10. q quits"
    );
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
    assert!(lines[0].starts_with("no answer since "), "{}", lines[0]);
    assert!(lines[0].contains("UTC · local · Testnet"), "{}", lines[0]);
    assert!(lines[1].starts_with("no answer from"), "{}", lines[1]);
    assert!(
        find(&lines, "Zebra").contains("3,160,000 tip"),
        "the last document stays"
    );
}

#[test]
fn a_remote_header_drops_parts_before_the_age() {
    let mut old = snap(TWO_NODES);
    old.label = "127.0.0.1:38712 · viewer (read-only)".into();
    old.got_at = Instant::now().checked_sub(Duration::from_secs(20));
    let state = State::default();
    let line = view::header_line(&old, &state, 80);
    assert!(line.starts_with("no answer since "), "{line}");
    assert!(
        line.ends_with(" UTC · 127.0.0.1:38712 · viewer (read-only) · Testnet"),
        "{line}"
    );
    old.got_at = Some(Instant::now());
    let line = view::header_line(&old, &state, 80);
    assert_eq!(
        line,
        "127.0.0.1:38712 · viewer (read-only) · Testnet · updated 0 s ago"
    );
    let line = view::header_line(&old, &state, 100);
    assert_eq!(
        line,
        "127.0.0.1:38712 · viewer (read-only) · Testnet · 1 running · 1 failed · updated 0 s ago"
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
        .map(|id| (NodeId::new(id).expect("an id"), "running"))
        .into();
    let networks = [Network::Mainnet, Network::Testnet];
    let mut state = State::default();
    let press = |state: &mut State, code| on_key(state, key(code), &ids, &networks, None);
    assert_eq!(press(&mut state, KeyCode::Char('q')), Some(Effect::Quit));
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(
        on_key(&mut state, ctrl_c, &ids, &networks, None),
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
    on_key(&mut state, key(KeyCode::Char('n')), &[], &networks, None);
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
    let parsed = parsed.expect("parsed");
    assert_eq!(parsed.config, Some("/etc/zeal/headless.toml".into()));
    assert!(parsed.once);
    let parsed = super::parse(&args(&[
        "--url",
        "https://zeal.example.org",
        "--token-file",
        "t",
    ]));
    let parsed = parsed.expect("parsed");
    assert_eq!(parsed.url.as_deref(), Some("https://zeal.example.org"));
    assert_eq!(parsed.token_file, Some("t".into()));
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
    let ids = [(id("a"), "running"), (id("b"), "running")];
    let mut state = State::default();
    let press = |state: &mut State, code| on_key(state, key(code), &ids, &[], None);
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
        on_key(&mut State::default(), key(KeyCode::Enter), &[], &[], None),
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

#[test]
fn a_set_cookie_gives_its_name_and_value() {
    let local = "zeal-9901=abc_DEF-123; Path=/; HttpOnly; SameSite=Strict; Max-Age=28800";
    assert_eq!(cookie_of(local).as_deref(), Some("zeal-9901=abc_DEF-123"));
    let secure = "__Host-zeal=xyz; Secure; Path=/; HttpOnly";
    assert_eq!(cookie_of(secure).as_deref(), Some("__Host-zeal=xyz"));
    assert_eq!(cookie_of("no pair; Path=/"), None);
    assert_eq!(cookie_of("=value"), None);
}

#[test]
fn the_url_is_https_or_plain_http_to_this_computer() {
    for ok in [
        "https://zeal.example.org",
        "https://zeal.example.org/",
        "https://zeal.example.org:8443",
        "http://127.0.0.1:9901",
        "http://localhost:9901/",
    ] {
        assert!(url_of(ok).is_ok(), "{ok}");
    }
    let refused = |url: &str| url_of(url).expect_err(url);
    assert!(refused("http://zeal.example.org").contains("ssh tunnel"));
    assert!(refused("ftp://zeal.example.org").contains("ssh tunnel"));
    assert!(refused("https://zeal.example.org/zeal").contains("address alone"));
    assert!(refused("https://zeal.example.org/?a=b").contains("address alone"));
    assert!(refused("https://user:pass@zeal.example.org").contains("user name"));
    assert!(refused("http://user@127.0.0.1:9901").contains("ssh tunnel"));
    assert!(refused("zeal.example.org").contains("--url"));
}

#[test]
fn the_token_comes_from_the_environment_or_a_file() {
    let dir = tempfile::tempdir().expect("a folder");
    let file = dir.path().join("token");
    std::fs::write(&file, "  zeal_v_abc\n").expect("written");
    let env = || Some("zeal_a_env".to_string());
    assert_eq!(token_of(env(), Some(&file)).as_deref(), Ok("zeal_a_env"));
    assert_eq!(token_of(None, Some(&file)).as_deref(), Ok("zeal_v_abc"));
    assert_eq!(
        token_of(Some(String::new()), Some(&file)).as_deref(),
        Ok("zeal_v_abc")
    );
    let err = token_of(Some(String::new()), None).expect_err("no token");
    assert!(err.contains("set ZEAL_TOKEN or --token-file"), "{err}");
    std::fs::write(&file, " \n").expect("written");
    assert!(
        token_of(None, Some(&file))
            .expect_err("empty")
            .contains("empty")
    );
    std::fs::write(&file, "a".repeat(300)).expect("written");
    assert!(
        token_of(None, Some(&file))
            .expect_err("long")
            .contains("256")
    );
    let missing = dir.path().join("missing");
    assert!(
        token_of(None, Some(&missing))
            .expect_err("gone")
            .contains("cannot be read")
    );
    let args = |list: &[&str]| list.iter().map(Into::into).collect::<Vec<_>>();
    let err = super::parse(&args(&[
        "--url",
        "https://zeal.example.org",
        "--token",
        "x",
    ]));
    assert!(
        err.expect_err("refused")
            .contains("never goes on the command line")
    );
    let config = super::Args {
        config: Some("/etc/zeal/headless.toml".into()),
        ..super::Args::default()
    };
    let err = super::remote("https://zeal.example.org", &config).expect_err("both");
    assert!(err.contains("--config"), "{err}");
}

#[test]
fn log_lines_keep_the_newest_and_follow_one_node() {
    let line = |seq: u64| LogLine {
        seq,
        stream: LogStream::Stdout,
        timestamp: None,
        level: None,
        spans: None,
        target: None,
        message: format!("line {seq}"),
        dropped: None,
        event: None,
    };
    let mut logs = Logs::default();
    logs.focus(Some(id("zebra-1")));
    logs.add((0..150).map(line).collect());
    logs.add(vec![LogLine::gap_marker(40, 189)]);
    logs.add((190..250).map(line).collect());
    assert_eq!(logs.since, 250);
    assert_eq!(logs.lines.len(), LOG_LINES);
    assert_eq!(logs.lines.front().map(|line| line.seq), Some(11));
    // The node made again starts its lines over.
    logs.add((0..3).map(line).collect());
    assert_eq!(logs.lines.len(), 3);
    logs.focus(Some(id("zebra-1")));
    assert_eq!(logs.since, 3, "the same node keeps its lines");
    logs.focus(Some(id("zakura-1")));
    assert_eq!((logs.since, logs.lines.len()), (0, 0));
}

#[test]
fn a_gap_shows_as_lines_lost() {
    let mut snap = snap(TWO_NODES);
    snap.label = "zeal.example.org · viewer (read-only)".into();
    let gap = LogLine::gap_marker(12, 99);
    snap.logs = Some((id("zebrad-testnet"), vec![gap]));
    let state = State {
        mode: Mode::Detail(id("zebrad-testnet")),
        ..State::default()
    };
    let lines = lines(&screen(&snap, &state, true, (80, 24)));
    find(&lines, "… 12 lines lost");
}

#[test]
fn a_viewers_header_says_read_only() {
    let mut snap = snap(TWO_NODES);
    snap.role = Some(Role::Viewer);
    snap.label = "zeal.example.org · viewer (read-only)".into();
    let lines = lines(&screen(&snap, &State::default(), true, (80, 24)));
    assert!(
        lines[0].contains("zeal.example.org · viewer (read-only) · Testnet"),
        "{}",
        lines[0]
    );
}

#[tokio::test]
async fn the_client_signs_in_with_either_token_and_runs_commands() {
    let (admin, viewer) = (token("zeal_a_", 'a'), token("zeal_v_", 'v'));
    let addr = serve_tokens(&admin, &viewer);
    let base = url_of(&format!("http://{addr}")).expect("a loopback URL");
    for (token, role) in [(&admin, Role::Admin), (&viewer, Role::Viewer)] {
        let mut remote = Remote::new(base.clone(), token.clone()).expect("a client");
        remote.sign_in().await.expect("signed in");
        let session = remote.session().await.expect("a session");
        assert_eq!(session.role, role);
        let said: String = (remote.invoke("get_status", json!({"node": "fake-0"})).await)
            .expect("the fake answers");
        assert_eq!(said, "GetStatus");
    }
    // A session that ended signs in again.
    let mut remote = Remote::new(base.clone(), admin.clone()).expect("a client");
    let said: String = (remote.invoke("get_status", json!({"node": "fake-0"})).await)
        .expect("signed in on the 401");
    assert_eq!(said, "GetStatus");
    let said = remote
        .invoke::<String>("remove_node", json!({"node": "fake-0"}))
        .await;
    assert_eq!(said, Err("refused".into()));
    let mut wrong = Remote::new(base, token("zeal_a_", 'b')).expect("a client");
    assert_eq!(wrong.sign_in().await, Err("the token was refused".into()));
    let err = format!("{wrong:?}");
    assert!(!err.contains("zeal_a_"), "the token is never shown: {err}");
}

#[test]
fn only_an_admin_starts_or_stops_a_node() {
    let ids = [
        (id("up"), "running"),
        (id("down"), "stopped"),
        (id("broken"), "failed:port_in_use"),
        (id("waiting"), "backoff"),
        (id("going"), "stopping"),
    ];
    let press = |state: &mut State, code, role| on_key(state, key(code), &ids, &[], role);
    for (role, note) in [(None, READ_ONLY), (Some(Role::Viewer), VIEWER)] {
        let mut state = State::default();
        assert_eq!(press(&mut state, KeyCode::Char('x'), role), None);
        assert_eq!(
            (state.mode, state.note.as_deref()),
            (Mode::Table, Some(note))
        );
    }
    let admin = Some(Role::Admin);
    // The node's state picks what it can take.
    let cases = [
        (0, 's', Err("already running")),
        (0, 'x', Ok(Action::Stop)),
        (0, 'R', Ok(Action::Restart)),
        (1, 's', Ok(Action::Start)),
        (1, 'x', Err("already stopped")),
        (1, 'R', Err("only a running node restarts; it is stopped")),
        (2, 's', Ok(Action::Start)),
        (2, 'x', Err("already stopped")),
        (3, 'x', Ok(Action::Stop)),
        (3, 's', Err("already running")),
        (4, 's', Err("it is stopping")),
        (4, 'R', Err("it is stopping")),
    ];
    for (at, code, want) in cases {
        let mut state = State {
            selected: at,
            ..State::default()
        };
        assert_eq!(press(&mut state, KeyCode::Char(code), admin), None);
        match want {
            Ok(action) => {
                let back = Box::new(Mode::Table);
                assert_eq!(state.mode, Mode::Confirm(action, ids[at].0.clone(), back));
            }
            Err(why) => assert_eq!(state.note.as_deref(), Some(why), "{at} {code}"),
        }
    }
    // y runs it and goes back; any other key cancels.
    let mut state = State {
        mode: Mode::Detail(id("down")),
        ..State::default()
    };
    press(&mut state, KeyCode::Char('s'), admin);
    let asked = press(&mut state, KeyCode::Char('y'), admin);
    assert_eq!(
        asked,
        Some(Effect::Ask(Ask::Act(Action::Start, id("down"))))
    );
    assert_eq!(state.mode, Mode::Detail(id("down")));
    press(&mut state, KeyCode::Char('s'), admin);
    assert_eq!(press(&mut state, KeyCode::Char('n'), admin), None);
    assert_eq!(state.mode, Mode::Detail(id("down")));
    assert_eq!(state.note.as_deref(), Some("cancelled"));
    press(&mut state, KeyCode::Char('r'), admin);
    assert_eq!(state.note, None, "a note lasts until the next key");
    assert_eq!(Action::Restart.command(), "restart_node");
}

#[test]
fn the_question_replaces_the_footer() {
    let mut snap = snap(TWO_NODES);
    snap.role = Some(Role::Admin);
    let admin = lines(&screen(&snap, &State::default(), true, (80, 24)));
    assert!(
        admin[23].starts_with(
            "q quit · ↑/↓ select · n network · r refresh · s start · x stop · R restart"
        ),
        "{}",
        admin[23]
    );
    let state = State {
        mode: Mode::Confirm(Action::Stop, id("zebrad-testnet"), Box::new(Mode::Table)),
        ..State::default()
    };
    let lines = lines(&screen(&snap, &state, true, (80, 24)));
    assert_eq!(
        lines[23].trim_end(),
        "Stop Zebra · Testnet? y to confirm, any other key cancels"
    );
    find(&lines, "> Zebra ·");
    snap.said = Some(("stop_node zebrad-testnet: done".into(), Instant::now()));
    let said = self::lines(&screen(&snap, &State::default(), true, (80, 24)));
    assert_eq!(said[23].trim_end(), "stop_node zebrad-testnet: done");
    snap.said = Some(("old".into(), Instant::now() - Duration::from_secs(11)));
    let gone = self::lines(&screen(&snap, &State::default(), true, (80, 24)));
    assert!(gone[23].starts_with("q quit"), "{}", gone[23]);
}

#[tokio::test]
async fn an_admin_stops_a_node_and_a_viewer_is_refused() {
    let (admin, viewer) = (token("zeal_a_", 'a'), token("zeal_v_", 'v'));
    let addr = serve_tokens(&admin, &viewer);
    let base = url_of(&format!("http://{addr}")).expect("a loopback URL");
    let mut remote = Remote::new(base.clone(), admin).expect("a client");
    let said: String =
        (remote.invoke("stop_node", json!({"node": "fake-0"})).await).expect("an admin stops it");
    assert_eq!(said, "StopNode");
    let mut remote = Remote::new(base, viewer).expect("a client");
    let said = remote
        .invoke::<String>("stop_node", json!({"node": "fake-0"}))
        .await;
    assert_eq!(said, Err("refused for this session's role".into()));
}
