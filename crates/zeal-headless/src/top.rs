//! `zeal-headless top`: a terminal view of Zeal's nodes, like `top` (docs/HEADLESS.md,
//! "Terminal view"). It reads the local status server's document every 2 s, or with `--url` a
//! remote Zeal's through its website, and draws a header, the problems, and the Now table with
//! a Total row and Zeal's own cost. `--once`, or a stdout that is no terminal, prints one frame
//! as plain text.

mod keys;
mod source;
mod view;

#[cfg(test)]
mod tests;

use std::{
    ffi::OsString,
    io::{IsTerminal, Read},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use launcher_core::{http::DEFAULT_ADDR, settings};
use launcher_types::{is_loopback_http_url, status::Mode};
use ratatui::{
    DefaultTerminal,
    buffer::Buffer,
    crossterm::event::{self, Event},
    layout::Rect,
};
use reqwest_tls::Url;
use tokio::sync::{mpsc::UnboundedSender, watch};

use crate::{
    config,
    headless::{FAILED, INVALID, config_path, paths},
};
use keys::{Effect, State};
use source::{Ask, Remote, Snapshot, Source};

pub const USAGE: &str = "top [--config PATH] [--url URL [--token-file PATH]] [--once]";
/// The longest token file read, in bytes: a token is 50.
const TOKEN_MAX: usize = 256;
/// How long `--once` waits for the first document.
const FIRST: Duration = Duration::from_secs(10);
/// How often the loop looks for a key, and redraws at least, for the header's age.
const POLL: Duration = Duration::from_millis(200);
const REDRAW: Duration = Duration::from_secs(1);
/// `--once`'s width without `$COLUMNS`.
const WIDTH: u16 = 100;

/// Runs `top` with the arguments after it, and returns the exit code.
pub fn main(args: &[OsString]) -> u8 {
    let args = match parse(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("zeal-headless top: {err}\nusage: zeal-headless {USAGE}");
            return INVALID;
        }
    };
    let once = args.once;
    let (source, message) = match &args.url {
        Some(url) => match remote(url, &args) {
            Ok(remote) => (Source::Remote(Box::new(remote)), None),
            Err(err) => {
                eprintln!("zeal-headless top: {err}");
                return INVALID;
            }
        },
        // A file that cannot be read leaves the default address, and says why on the screen.
        None => match config::load(&config_path(args.config)) {
            Ok(config) => {
                let file = config.zeal.status_addr;
                let saved = file.is_none().then(|| {
                    let saved = settings::peek(&paths(&config.data_dir), Mode::Headless);
                    saved.ok().and_then(|(settings, _)| settings.status_addr)
                });
                match status_addr(file, saved.flatten()) {
                    Ok(addr) => {
                        let data = Some(config.data_dir);
                        (Source::Local { addr, data }, None)
                    }
                    Err(err) => {
                        eprintln!("zeal-headless top: {err}");
                        return INVALID;
                    }
                }
            }
            Err(err) => (
                Source::Local {
                    addr: DEFAULT_ADDR,
                    data: None,
                },
                Some(format!("headless.toml not read: {err}")),
            ),
        },
    };
    let remote = matches!(source, Source::Remote(_));
    let quit = Arc::new(AtomicBool::new(false));
    let (asks, snaps) = match source::spawn(source, Arc::clone(&quit)) {
        Ok(spawned) => spawned,
        Err(err) => {
            eprintln!("zeal-headless top: could not start the fetcher: {err}");
            return FAILED;
        }
    };
    // A refused token says so before the screen opens.
    if remote && let Err(err) = signed_in(&snaps, &quit) {
        eprintln!("zeal-headless top: {}", view::clean(&err));
        return FAILED;
    }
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

/// `top`'s arguments.
#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    config: Option<PathBuf>,
    once: bool,
    url: Option<String>,
    token_file: Option<PathBuf>,
}

/// `--config PATH`, `--url URL`, `--token-file PATH` and `--once`. A token is never an
/// argument: others can read a command line.
fn parse(args: &[OsString]) -> Result<Args, String> {
    let mut parsed = Args::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = |what: &str| match args.next() {
            Some(given) => Ok(given.clone()),
            None => Err(format!("{what} needs a value")),
        };
        match arg.to_str() {
            Some("--once") => parsed.once = true,
            Some("--config") => parsed.config = Some(value("--config")?.into()),
            Some("--token-file") => parsed.token_file = Some(value("--token-file")?.into()),
            Some("--url") => match value("--url")?.into_string() {
                Ok(url) => parsed.url = Some(url),
                Err(_) => return Err("--url is not text".into()),
            },
            Some(arg) if arg.starts_with("--token") => {
                return Err(
                    "a token never goes on the command line: set ZEAL_TOKEN or use --token-file"
                        .into(),
                );
            }
            _ => return Err(format!("unknown argument {}", arg.to_string_lossy())),
        }
    }
    Ok(parsed)
}

/// The website at `url`, with the token from `$ZEAL_TOKEN` or `--token-file`.
fn remote(url: &str, args: &Args) -> Result<Remote, String> {
    if args.config.is_some() {
        return Err("--config is this computer's Zeal: leave it out with --url".into());
    }
    let base = url_of(url)?;
    let token = token_of(std::env::var("ZEAL_TOKEN").ok(), args.token_file.as_deref())?;
    Remote::new(base, token)
}

/// `text` as a website's address: https, or plain http to this computer, with no user, no path
/// but `/` and no query.
fn url_of(text: &str) -> Result<Url, String> {
    let url = Url::parse(text).map_err(|err| format!("--url {text}: {err}"))?;
    match url.scheme() {
        "https" => {}
        "http" if is_loopback_http_url(text) => {}
        _ => return Err("plain http only to this computer: use https or an ssh tunnel".into()),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("--url takes no user name or password: the token signs in".into());
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(
            "--url is the website's address alone, such as https://zeal.example.org".into(),
        );
    }
    Ok(url)
}

/// The token: `$ZEAL_TOKEN` when set and not empty, else the file's text, trimmed.
fn token_of(env: Option<String>, file: Option<&Path>) -> Result<String, String> {
    if let Some(token) = env.map(|token| token.trim().to_owned())
        && !token.is_empty()
    {
        return Ok(token);
    }
    let Some(file) = file else {
        return Err("--url needs a token: set ZEAL_TOKEN or --token-file".into());
    };
    let shown = file.display();
    let mut text = String::new();
    let read = std::fs::File::open(file).and_then(|file| {
        // One byte past the limit says the file is too long.
        let limit = u64::try_from(TOKEN_MAX + 1).unwrap_or(u64::MAX);
        file.take(limit).read_to_string(&mut text)
    });
    read.map_err(|err| format!("the token file {shown} cannot be read: {err}"))?;
    let token = text.trim();
    if text.len() > TOKEN_MAX {
        Err(format!(
            "the token file {shown} is longer than {TOKEN_MAX} bytes"
        ))
    } else if token.is_empty() {
        Err(format!("the token file {shown} is empty"))
    } else {
        Ok(token.to_owned())
    }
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
            nodes
                .map(|node| (node.id.clone(), node.state.as_str()))
                .collect()
        });
        match keys::on_key(&mut state, key, &ids, &networks, snap.role) {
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

/// Waits until the fetcher has signed in to the website, within [`FIRST`]; else why not.
fn signed_in(snaps: &watch::Receiver<Snapshot>, quit: &AtomicBool) -> Result<(), String> {
    let since = Instant::now();
    loop {
        let snap = snaps.borrow().clone();
        match (snap.role, snap.error) {
            (Some(_), _) => return Ok(()),
            (None, Some(err)) => return Err(err),
            _ if since.elapsed() >= FIRST => return Err("the website did not answer".into()),
            _ if quit.load(Ordering::Relaxed) => return Err("interrupted".into()),
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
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
        .filter(|cols| (view::MIN_WIDTH..=1000).contains(cols))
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
