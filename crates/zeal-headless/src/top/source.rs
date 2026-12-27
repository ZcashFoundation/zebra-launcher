//! Where `top` reads Zeal from: the local status server's document. A std thread runs the
//! fetcher on its own current-thread runtime, so the screen's loop stays synchronous; the two
//! talk over channels only.

use std::{
    error::Error,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use launcher_types::status::StatusDoc;
use reqwest_tls::{Client, redirect::Policy};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::{
        mpsc::{self, UnboundedReceiver, UnboundedSender},
        watch,
    },
    time::{Instant, MissedTickBehavior},
};

/// How often the document is fetched. The status server answers from bytes it already holds,
/// so a fetch every 2 s costs Zeal less than a website tab, which asks for more every second.
pub const EVERY: Duration = Duration::from_secs(2);
/// The shortest gap between two fetches that `r` asks for.
pub const REFRESH_GAP: Duration = Duration::from_secs(1);
/// The longest a fetch may take, its connection included.
pub const TIMEOUT: Duration = Duration::from_secs(5);

/// Where to read from.
#[derive(Clone, Debug)]
pub enum Source {
    /// The status server at this address: `GET /status`.
    Local(SocketAddr),
}

impl Source {
    /// The header's word for it.
    fn label(&self) -> String {
        match self {
            Source::Local(_) => "local".into(),
        }
    }
}

/// What the screen asks the fetcher for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    /// Fetch now, unless the last fetch was under [`REFRESH_GAP`] ago.
    Refresh,
}

/// What the screen shows: the newest document, kept when a later fetch fails.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub doc: Option<Arc<StatusDoc>>,
    /// The source in a word: `local`.
    pub label: String,
    /// Why the newest fetch failed; `None` after one that worked.
    pub error: Option<String>,
    /// When the document was fetched.
    pub got_at: Option<std::time::Instant>,
}

/// Starts the fetcher on its own thread, and a task that sets `quit` on SIGINT, SIGTERM or
/// SIGHUP. It stops once the screen drops its sender.
pub fn spawn(
    source: Source,
    quit: Arc<AtomicBool>,
) -> std::io::Result<(UnboundedSender<Ask>, watch::Receiver<Snapshot>)> {
    let (asks, asked) = mpsc::unbounded_channel();
    let (tx, rx) = watch::channel(Snapshot {
        label: source.label(),
        ..Snapshot::default()
    });
    std::thread::Builder::new()
        .name("top-fetch".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            match runtime {
                Ok(runtime) => runtime.block_on(run(source, asked, tx, quit)),
                Err(err) => tx.send_modify(|snap| {
                    snap.error = Some(format!("could not start the async runtime: {err}"));
                }),
            }
        })?;
    Ok((asks, rx))
}

/// Sets `quit` at the first SIGINT, SIGTERM or SIGHUP.
async fn signals(quit: Arc<AtomicBool>) {
    let (Ok(mut int), Ok(mut term), Ok(mut hup)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        return;
    };
    tokio::select! {
        _ = int.recv() => {}
        _ = term.recv() => {}
        _ = hup.recv() => {}
    }
    quit.store(true, Ordering::Relaxed);
}

/// Fetches every [`EVERY`], and at once on [`Ask::Refresh`]: one request at a time.
async fn run(
    source: Source,
    mut asked: UnboundedReceiver<Ask>,
    tx: watch::Sender<Snapshot>,
    quit: Arc<AtomicBool>,
) {
    tokio::spawn(signals(quit));
    let client = match client() {
        Ok(client) => client,
        Err(err) => {
            tx.send_modify(|snap| snap.error = Some(err));
            return;
        }
    };
    let mut every = tokio::time::interval(EVERY);
    every.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last: Option<Instant> = None;
    loop {
        tokio::select! {
            _ = every.tick() => {}
            ask = asked.recv() => match ask {
                None => return,
                Some(Ask::Refresh) if last.is_some_and(|at| at.elapsed() < REFRESH_GAP) => continue,
                Some(Ask::Refresh) => every.reset(),
            },
        }
        last = Some(Instant::now());
        let got = match &source {
            Source::Local(addr) => status(&client, &format!("http://{addr}/status")).await,
        };
        tx.send_modify(|snap| match got {
            Ok(doc) => {
                snap.doc = Some(Arc::new(doc));
                snap.error = None;
                snap.got_at = Some(std::time::Instant::now());
            }
            Err(err) => snap.error = Some(err),
        });
    }
}

/// An HTTP client as launcher-core's: rustls with ring, the user agent `zeal`, and no
/// redirects.
fn client() -> Result<Client, String> {
    // Only the first install in the process takes.
    let _ = rustls::crypto::ring::default_provider().install_default();
    Client::builder()
        .user_agent("zeal")
        .redirect(Policy::none())
        .connect_timeout(TIMEOUT)
        .timeout(TIMEOUT)
        .build()
        .map_err(|err| format!("no HTTP client: {err}"))
}

/// `GET url`, as a status document.
async fn status(client: &Client, url: &str) -> Result<StatusDoc, String> {
    let said = |err: reqwest_tls::Error| format!("no answer from {url}: {}", chain(&err));
    let answer = client.get(url).send().await.map_err(said)?;
    let answer = answer.error_for_status().map_err(said)?;
    let body = answer.bytes().await.map_err(said)?;
    serde_json::from_slice(&body).map_err(|err| format!("{url} is not a status document: {err}"))
}

/// `err` and its sources, each after a colon.
fn chain(err: &dyn Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(err) = source {
        text = format!("{text}: {err}");
        source = err.source();
    }
    text
}
