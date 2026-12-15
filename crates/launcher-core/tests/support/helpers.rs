//! Helpers shared by the integration tests, included with
//! `#[path = "support/helpers.rs"] mod support;` (a file directly under
//! `tests/` would be a test target of its own). Each test file compiles the
//! whole module and uses the part it needs.

#![allow(dead_code)]

use std::{
    future::Future,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use launcher_core::{
    monitor::{self, Cadence, MonitorConfig, MonitorOutput},
    policy::RestartPolicy,
    process::ZebradCommand,
    supervisor::{self, BeforeSpawn, Listener, SupervisorConfig, SupervisorHandle},
};
use launcher_types::{LogLine, PortRole, Status};
use tokio::{sync::mpsc, time::timeout};
use tracing::{
    Event, Level, Subscriber,
    field::{Field, Visit},
    span,
};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

/// The limit on every await of the fake-zebrad tests.
pub const LIMIT: Duration = Duration::from_secs(20);

/// `future`, or a panic naming `what` once `limit` has passed, so a hang
/// fails fast instead of stalling the test run.
pub async fn within_limit<F: Future>(limit: Duration, what: &str, future: F) -> F::Output {
    timeout(limit, future)
        .await
        .unwrap_or_else(|_| panic!("{what} did not finish within {limit:?}"))
}

/// [`within_limit`] with [`LIMIT`].
pub async fn within<F: Future>(future: F) -> F::Output {
    within_limit(LIMIT, "the operation", future).await
}

/// The ports [`free_ports`] has handed out in this test binary, a bit each: a
/// port one test freed again is never another test's, as the system may hand
/// it out again.
static HANDED_OUT: [AtomicU64; 1024] = [const { AtomicU64::new(0) }; 1024];

/// Claims `port` for a test; false when it was handed out before.
fn claim(port: u16) -> bool {
    let bit = 1u64 << (port % 64);
    HANDED_OUT[usize::from(port / 64)].fetch_or(bit, Ordering::SeqCst) & bit == 0
}

/// `n` ports that were free a moment ago and that no other test of this
/// binary got.
pub fn free_ports(n: usize) -> Vec<u16> {
    // Every port bound here stays bound until the end, so the system hands
    // out a new one each time.
    let mut held = Vec::new();
    let mut ports = Vec::new();
    while ports.len() < n {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a free port");
        let port = listener.local_addr().expect("address").port();
        if claim(port) {
            ports.push(port);
        }
        held.push(listener);
    }
    ports
}

/// The `[rpc]` table of a test zebrad's `zebrad.toml`, with its endpoint on a loopback port
/// free a moment ago and its cookie in `cookie_dir`, and the listener a supervisor checks
/// before each spawn and reports as the run's `Status.rpc_addr`.
pub fn rpc_endpoint(cookie_dir: &Path) -> (String, Listener) {
    let addr = SocketAddr::from(([127, 0, 0, 1], free_ports(1)[0]));
    let dir = toml_edit::Value::from(cookie_dir.to_str().expect("a UTF-8 test directory"));
    let toml = format!("[rpc]\nlisten_addr = \"{addr}\"\ncookie_dir = {dir}\n");
    (
        toml,
        Listener {
            role: PortRole::Rpc,
            addr,
        },
    )
}

/// A step before each spawn that writes nothing and gives `listeners`, which the spawn checks
/// and its run records, as a node's runtime gives its ports.
pub fn listening(listeners: Vec<Listener>) -> Option<BeforeSpawn> {
    Some(BeforeSpawn(Arc::new(move |_| listeners.clone())))
}

/// A supervisor with the RPC monitor a node's runtime gives it, which marks each run ready
/// once its zebrad answers `getblockchaininfo`. It dereferences to the supervisor's handle;
/// the monitor stops with its outputs, so they are kept here.
#[derive(Clone, Debug)]
pub struct Monitored {
    pub handle: SupervisorHandle,
    pub monitor: MonitorOutput,
}

impl std::ops::Deref for Monitored {
    type Target = SupervisorHandle;

    fn deref(&self) -> &SupervisorHandle {
        &self.handle
    }
}

/// Spawns `config`'s supervisor and its RPC monitor, which reads zebrad's cookie at
/// `cookie_file` and polls every 50 ms.
pub fn spawn_monitored(config: SupervisorConfig, cookie_file: PathBuf) -> Monitored {
    let handle = supervisor::spawn(config).expect("spawn supervisor");
    let monitor = monitor::spawn(
        handle.watch_status(),
        MonitorConfig {
            supervisor: Some(handle.clone()),
            ..MonitorConfig::new(cookie_file, Cadence::uniform(Duration::from_millis(50)))
        },
    );
    Monitored { handle, monitor }
}

/// The `fake-zebrad` binary Cargo built for these tests.
pub fn fake_zebrad() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fake-zebrad"))
}

/// `fake-zebrad -c config start` in `mode` (`FAKE_ZEBRAD_MODE`), with a
/// 50 ms heartbeat.
pub fn fake_zebrad_command(mode: &str, config: &Path) -> ZebradCommand {
    let mut command = ZebradCommand::new(fake_zebrad(), config);
    command.env = vec![
        ("FAKE_ZEBRAD_MODE".into(), mode.into()),
        ("FAKE_ZEBRAD_HEARTBEAT_MS".into(), "50".into()),
    ];
    command
}

/// A supervisor configuration for fast tests: a 3 s stop grace, a 500 ms
/// exit drain, and restarts that back off 50 to 200 ms and give up after
/// three crashes within a minute. No pid file and no log file.
pub fn fast_supervisor_config(command: ZebradCommand) -> SupervisorConfig {
    let mut config = SupervisorConfig::new(command);
    config.stop_grace = Duration::from_secs(3);
    config.exit_drain = Duration::from_millis(500);
    config.restart = RestartPolicy {
        initial_backoff: Duration::from_millis(50),
        max_backoff: Duration::from_millis(200),
        window: Duration::from_secs(60),
        max_crashes: 3,
    };
    config
}

/// The IPv4 and IPv6 literals in `text`: 4 numbers joined by dots, or hex digits with 2 colons
/// or more.
pub fn ip_literals(text: &str) -> Vec<&str> {
    let v4 = text.split(|c: char| !(c.is_ascii_digit() || c == '.'));
    let v4 = v4.filter(|run| run.split('.').filter(|part| !part.is_empty()).count() >= 4);
    let v6 = text.split(|c: char| !(c.is_ascii_hexdigit() || c == ':'));
    v4.chain(v6.filter(|run| run.matches(':').count() >= 2))
        .collect()
}

/// The messages of `lines`.
pub fn messages(lines: &[Arc<LogLine>]) -> Vec<String> {
    lines.iter().map(|l| l.message.clone()).collect()
}

/// Whether a message in `lines` contains `needle`.
pub fn contains(lines: &[Arc<LogLine>], needle: &str) -> bool {
    lines.iter().any(|l| l.message.contains(needle))
}

/// Prints `lines`, so a failure on CI shows what zebrad said.
pub fn dump(lines: &[Arc<LogLine>]) {
    for line in lines {
        eprintln!("[{:?}] {}", line.stream, line.message);
    }
}

/// The status once `predicate` holds for it, within `limit`.
pub async fn wait_status(
    handle: &SupervisorHandle,
    limit: Duration,
    what: &str,
    predicate: impl FnMut(&Status) -> bool,
) -> Status {
    within_limit(limit, what, handle.wait_until(predicate))
        .await
        .expect("supervisor is alive")
}

/// An event: its target, its message, and the node it is about: its own `node` field, or else
/// that of the innermost span in its scope that has one.
#[derive(Debug)]
pub struct Line {
    pub target: String,
    pub message: String,
    pub node: Option<String>,
}

/// Sends each event at `level` from a target under `target`, with its node found the way the
/// app's log routing (`src-tauri/src/logging.rs`) finds the node a line is about.
pub struct Lines {
    pub target: &'static str,
    pub level: Level,
    pub tx: mpsc::UnboundedSender<Line>,
}

/// A span's `node` field.
struct NodeField(String);

/// The `node` and `message` fields of a span or an event.
#[derive(Default)]
struct FieldVisitor {
    node: Option<String>,
    message: Option<String>,
}

impl Visit for FieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "node" => self.node = Some(format!("{value:?}")),
            "message" => self.message = Some(format!("{value:?}")),
            _ => {}
        }
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Lines {
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        let mut fields = FieldVisitor::default();
        attrs.record(&mut fields);
        if let (Some(node), Some(span)) = (fields.node, ctx.span(id)) {
            span.extensions_mut().insert(NodeField(node));
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        if *meta.level() != self.level || !meta.target().starts_with(self.target) {
            return;
        }
        let mut fields = FieldVisitor::default();
        event.record(&mut fields);
        let node = fields.node.take().or_else(|| {
            ctx.event_scope(event)?
                .find_map(|span| span.extensions().get::<NodeField>().map(|n| n.0.clone()))
        });
        let _ = self.tx.send(Line {
            target: meta.target().to_owned(),
            message: fields.message.unwrap_or_default(),
            node,
        });
    }
}
