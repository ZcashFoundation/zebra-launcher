//! `top`'s screen rendered on ratatui's `TestBackend` from fixed status documents, its keys as
//! pure functions, and its address.

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use launcher_core::http::DEFAULT_ADDR;
use launcher_types::{Network, NodeId, status::StatusDoc};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    style::{Color, Modifier},
};

use super::{
    keys::{Effect, State, on_key},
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
        error: None,
        got_at: Some(Instant::now()),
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
