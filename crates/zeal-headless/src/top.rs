//! `zeal-headless top`: a terminal view of Zeal's nodes, like `top` (docs/HEADLESS.md,
//! "Terminal view"). It reads the local status server's document every 2 s and draws a
//! header, the problems, and the Now table with a Total row and Zeal's own cost. `--once`, or
//! a stdout that is no terminal, prints one frame as plain text.

mod keys;
mod source;
mod view;

#[cfg(test)]
mod tests;

use std::{
    ffi::OsString,
    io::IsTerminal,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use launcher_core::{http::DEFAULT_ADDR, settings};
use launcher_types::status::Mode;
use ratatui::{
    DefaultTerminal,
    buffer::Buffer,
    crossterm::event::{self, Event},
    layout::Rect,
};
use tokio::sync::{mpsc::UnboundedSender, watch};

use crate::{
    config,
    headless::{FAILED, INVALID, config_path, paths},
};
use keys::{Effect, State};
use source::{Ask, Snapshot, Source};

pub const USAGE: &str = "top [--config PATH] [--once]";
/// How long `--once` waits for the first document.
const FIRST: Duration = Duration::from_secs(10);
/// How often the loop looks for a key, and redraws at least, for the header's age.
const POLL: Duration = Duration::from_millis(200);
const REDRAW: Duration = Duration::from_secs(1);
/// `--once`'s width without `$COLUMNS`.
const WIDTH: u16 = 100;

/// Runs `top` with the arguments after it, and returns the exit code.
pub fn main(args: &[OsString]) -> u8 {
    let (path, once) = match parse(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("zeal-headless top: {err}\nusage: zeal-headless {USAGE}");
            return INVALID;
        }
    };
    // A file that cannot be read leaves the default address, and says why on the screen.
    let (addr, data, message) = match config::load(&config_path(path)) {
        Ok(config) => {
            let file = config.zeal.status_addr;
            let saved = file.is_none().then(|| {
                let saved = settings::peek(&paths(&config.data_dir), Mode::Headless);
                saved.ok().and_then(|(settings, _)| settings.status_addr)
            });
            match status_addr(file, saved.flatten()) {
                Ok(addr) => (addr, Some(config.data_dir), None),
                Err(err) => {
                    eprintln!("zeal-headless top: {err}");
                    return INVALID;
                }
            }
        }
        Err(err) => (
            DEFAULT_ADDR,
            None,
            Some(format!("headless.toml not read: {err}")),
        ),
    };
    let quit = Arc::new(AtomicBool::new(false));
    let (asks, snaps) = match source::spawn(Source::Local { addr, data }, Arc::clone(&quit)) {
        Ok(spawned) => spawned,
        Err(err) => {
            eprintln!("zeal-headless top: could not start the fetcher: {err}");
            return FAILED;
        }
    };
    let state = State {
        message,
        ..State::default()
    };
    if once || !std::io::stdout().is_terminal() {
        return print_once(snaps, &state, &quit);
    }
    let colors = std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    match ratatui::try_init() {
        Ok(terminal) => {
            let mut term = Term(terminal);
            match run(&mut term.0, &asks, snaps, state, &quit, colors) {
                Ok(()) => 0,
                Err(err) => {
                    drop(term);
                    eprintln!("zeal-headless top: {err}");
                    FAILED
                }
            }
        }
        Err(err) => {
            ratatui::restore();
            eprintln!("zeal-headless top: no terminal: {err}");
            FAILED
        }
    }
}

/// `--config PATH` and `--once`. A token is never an argument: others can read a command line.
fn parse(args: &[OsString]) -> Result<(Option<PathBuf>, bool), String> {
    let (mut path, mut once) = (None, false);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--once") => once = true,
            Some("--config") => match args.next() {
                Some(given) => path = Some(PathBuf::from(given)),
                None => return Err("--config needs a path".into()),
            },
            Some(arg) if arg.starts_with("--token") && arg != "--token-file" => {
                return Err(
                    "a token never goes on the command line: set ZEAL_TOKEN or use --token-file"
                        .into(),
                );
            }
            _ => return Err(format!("unknown argument {}", arg.to_string_lossy())),
        }
    }
    Ok((path, once))
}

/// Where the status server listens: `headless.toml`'s `status_addr` (`file`, `Some(None)` for
/// `""`, which serves none), else `launcher.json`'s (`saved`), else the default. A wildcard
/// address is read on loopback.
fn status_addr(
    file: Option<Option<SocketAddr>>,
    saved: Option<SocketAddr>,
) -> Result<SocketAddr, &'static str> {
    let addr = match file {
        Some(None) => {
            return Err("status_addr is \"\" in headless.toml: no status server; use --url");
        }
        Some(Some(addr)) => addr,
        None => saved.unwrap_or(DEFAULT_ADDR),
    };
    let ip = match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    Ok(SocketAddr::new(ip, addr.port()))
}

/// The terminal, restored when dropped. `ratatui::try_init`'s panic hook restores it on a
/// panic; launcher-core's hook and the log subscriber are not installed, as they would write
/// over the screen.
struct Term(DefaultTerminal);

impl Drop for Term {
    fn drop(&mut self) {
        ratatui::restore();
    }
}

/// The screen's loop, until a key or a signal quits.
fn run(
    terminal: &mut DefaultTerminal,
    asks: &UnboundedSender<Ask>,
    mut snaps: watch::Receiver<Snapshot>,
    mut state: State,
    quit: &AtomicBool,
    colors: bool,
) -> std::io::Result<()> {
    let mut drawn: Option<Instant> = None;
    let mut dirty = true;
    while !quit.load(Ordering::Relaxed) {
        dirty |= snaps.has_changed().unwrap_or(false);
        let snap = snaps.borrow_and_update().clone();
        if let Some(ask) = keys::settle(&mut state, snap.doc.as_deref()) {
            let _ = asks.send(ask);
        }
        if dirty || drawn.is_none_or(|at| at.elapsed() >= REDRAW) {
            terminal.draw(|frame| view::draw(frame, &snap, &state, colors))?;
            (drawn, dirty) = (Some(Instant::now()), false);
        }
        if !event::poll(POLL)? {
            continue;
        }
        dirty = true;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        let doc = snap.doc.as_deref();
        let networks = keys::networks(doc);
        let shown = doc.and_then(|doc| Some((doc, keys::shown(&state, doc)?)));
        let ids: Vec<_> = shown.map_or_else(Vec::new, |(doc, network)| {
            let nodes = doc.nodes.iter().filter(|node| node.network == network);
            nodes.map(|node| node.id.clone()).collect()
        });
        match keys::on_key(&mut state, key, &ids, &networks) {
            Some(Effect::Quit) => break,
            // The fetcher ends only after the loop, which drops its sender.
            Some(Effect::Ask(ask)) => {
                let _ = asks.send(ask);
            }
            None => {}
        }
    }
    Ok(())
}

/// `--once`: the first document as plain text at `$COLUMNS` (else [`WIDTH`]), 0; or the error,
/// 1, when none came within [`FIRST`] or the first fetch failed.
fn print_once(snaps: watch::Receiver<Snapshot>, state: &State, quit: &AtomicBool) -> u8 {
    let since = Instant::now();
    let snap = loop {
        let snap = snaps.borrow().clone();
        let done = snap.doc.is_some() || snap.error.is_some();
        if done || since.elapsed() >= FIRST || quit.load(Ordering::Relaxed) {
            break snap;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if snap.doc.is_none() {
        let err = snap.error.as_deref().unwrap_or("no status document");
        eprintln!("zeal-headless top: {}", view::clean(err));
        return FAILED;
    }
    let width = std::env::var("COLUMNS")
        .ok()
        .and_then(|cols| cols.parse().ok());
    let width = width
        .filter(|cols| (40..=1000).contains(cols))
        .unwrap_or(WIDTH);
    println!("{}", plain(&snap, state, width));
    0
}

/// The screen without its keys, as plain text at `width`, each line without trailing spaces.
fn plain(snap: &Snapshot, state: &State, width: u16) -> String {
    let area = Rect::new(0, 0, width, view::height(snap, state, width));
    let mut buf = Buffer::empty(area);
    view::render(area, &mut buf, snap, state, false, false);
    let lines = (0..area.height).map(|y| {
        let line: String = (0..width).map(|x| buf[(x, y)].symbol()).collect();
        line.trim_end().to_owned()
    });
    lines.collect::<Vec<_>>().join("\n")
}
