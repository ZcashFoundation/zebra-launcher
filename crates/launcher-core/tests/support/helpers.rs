//! Helpers shared by the integration tests, included with
//! `#[path = "support/helpers.rs"] mod support;` (a file directly under
//! `tests/` would be a test target of its own). Each test file compiles the
//! whole module and uses the part it needs.

#![allow(dead_code)]

use std::{
    cell::RefCell,
    ffi::OsStr,
    future::Future,
    net::{Ipv4Addr, SocketAddr},
    ops::Range,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use launcher_core::{
    monitor::{self, Cadence, MonitorConfig, MonitorOutput},
    policy::RestartPolicy,
    process::{InheritNone, ZebradCommand},
    registry::port_refusal,
    rpc::RpcClient,
    supervisor::{self, BeforeSpawn, Listener, SupervisorConfig, SupervisorHandle},
};
use launcher_types::{LogLine, PortRole, Status};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
    time::timeout,
};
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

/// Ends the test binary, naming the test, if the calling thread, the test's own, still runs
/// once `limit` has passed. [`within_limit`] cannot end a test whose runtime is wedged: with
/// every worker blocked no timer fires, and the test would run until CI cancels the job hours
/// later. The watch ends with the thread, once the test's runtime is dropped, whether the test
/// passed or failed.
pub fn end_if_hung(limit: Duration) {
    thread_local! {
        /// The watches armed on this thread: each sees its channel close when the thread ends.
        static ARMED: RefCell<Vec<std::sync::mpsc::Sender<()>>> = const { RefCell::new(Vec::new()) };
    }
    let (armed, ended) = std::sync::mpsc::channel();
    ARMED.with_borrow_mut(|watches| watches.push(armed));
    let test = std::thread::current().name().unwrap_or("a test").to_owned();
    std::thread::spawn(move || {
        if ended.recv_timeout(limit) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            // Not through libtest's capture of the test's output, which ends with the binary.
            let line = format!("{test} did not end within {limit:?}: ending the test binary\n");
            let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
            std::process::exit(101);
        }
    });
}

/// The ports [`free_ports`] hands out: below every system's ephemeral range (Linux
/// 32768-60999, macOS and Windows 49152-65535). The system gives a port of that range to each
/// socket bound to port 0 and to each outgoing connection, of this binary or of any other
/// program, so it could give one a test had been handed and had freed again before its node
/// probed it, and the node's add or start found the port in use. It holds none of the ports a
/// node gets by default (the kinds' defaults moved by 10,000: 28232, 28233, 29999...) and none
/// that zebra-network refuses to dial (26125).
const TEST_PORTS: Range<u16> = 20_000..26_000;

/// A test binary hands out the ports of a block of this many that it reserved
/// ([`reserve_block`]), and reserves another once they are all handed out.
const BLOCK: u16 = 100;

/// The first port of the block this binary hands ports out of and how many of its ports it
/// handed out, as `first << 16 | handed_out`; [`NO_BLOCK`] before its first block.
static HANDING_OUT: AtomicU32 = AtomicU32::new(NO_BLOCK);
const NO_BLOCK: u32 = u32::MAX;

/// A block of [`TEST_PORTS`] for this binary: its first port, which no test is handed, and a
/// listener on that port. While the listener is open, another test binary that runs meanwhile
/// finds the port held and takes another block. The first block tried depends on the process id,
/// so binaries that run at once seldom try the same ones. `None` when every block is held.
fn reserve_block() -> Option<(u16, std::net::TcpListener)> {
    let blocks = (TEST_PORTS.end - TEST_PORTS.start) / BLOCK;
    let start = u16::try_from(std::process::id() % u32::from(blocks)).expect("below `blocks`");
    (0..blocks)
        .map(|i| TEST_PORTS.start + (start + i) % blocks * BLOCK)
        .find_map(|first| {
            let lock = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, first));
            lock.ok().map(|lock| (first, lock))
        })
}

/// The next port of this binary's block, which no other test got, of this binary or of
/// another that runs meanwhile. No thread waits on another: a thread that finds the block used
/// up reserves the next one, and keeps it only if no other thread moved to a block first.
fn next_port() -> u16 {
    loop {
        let state = HANDING_OUT.load(Ordering::SeqCst);
        let first = u16::try_from(state >> 16).expect("16 bits");
        let handed_out = u16::try_from(state & 0xFFFF).expect("16 bits");
        if state != NO_BLOCK && handed_out < BLOCK - 1 {
            let taken =
                HANDING_OUT.compare_exchange(state, state + 1, Ordering::SeqCst, Ordering::SeqCst);
            if taken.is_ok() {
                return first + 1 + handed_out;
            }
            continue;
        }
        let (first, lock) =
            reserve_block().expect("a block of test ports no other test binary holds");
        let moved = HANDING_OUT.compare_exchange(
            state,
            (u32::from(first) << 16) | 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        if moved.is_ok() {
            // Held for as long as the binary runs.
            std::mem::forget(lock);
            return first + 1;
        }
        // Another thread moved to a block first: this one is freed, and the port comes from
        // that thread's block.
        drop(lock);
    }
}

/// `n` ports that were free a moment ago and that no other test got, of this binary or of
/// another that runs meanwhile. A port is free when it binds over TCP on every address, as the
/// probe of a node's P2P port binds it ([`port_refusal`]): a bind that never listens. A process
/// forked meanwhile on another thread copies the probe's socket, and every process these tests
/// keep running closes that copy moments after its fork, as zebrad does ([`InheritNone`]). On
/// macOS a process spawned without it could keep the copy for as long as it runs, and macOS
/// refuses a bind of that exact address while a copy is open: the probe binds the loopback
/// addresses that a node's RPC, metrics and health listeners bind. On Linux a copy of a socket
/// that never listens holds the port from no probe and no listener; a listener's copy would, and
/// so would a UDP socket's, so the port is not probed over UDP.
pub fn free_ports(n: usize) -> Vec<u16> {
    std::iter::repeat_with(next_port)
        .filter(|&port| port_refusal(PortRole::P2p, port).is_none())
        .take(n)
        .collect()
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

/// A fake-zebrad started on its own by [`spawn_fake`], killed when dropped.
pub struct RunningFake {
    pub child: tokio::process::Child,
    /// A client of its RPC endpoint, with its cookie.
    pub client: RpcClient,
    /// Its health endpoint, if it was asked for one.
    pub health: Option<SocketAddr>,
    /// Its folder: its `zebrad.toml` and its cookie folder `rpc`.
    pub dir: tempfile::TempDir,
}

/// Starts `fake-zebrad -c zebrad.toml start` in a folder of its own, with `env`, its RPC
/// endpoint on a port it picks, and, with `health`, zebrad's health endpoint on a port free a
/// moment ago. Returns once they are open.
pub async fn spawn_fake(env: &[(&str, &OsStr)], health: bool) -> RunningFake {
    let dir = tempfile::tempdir().expect("a temporary folder");
    let cookie_dir = dir.path().join("rpc");
    let cookie_dir_toml = toml_edit::Value::from(cookie_dir.to_str().expect("a UTF-8 tempdir"));
    let health = health.then(|| SocketAddr::from(([127, 0, 0, 1], free_ports(1)[0])));
    let health_toml = health.map_or_else(String::new, |addr| {
        format!("[health]\nlisten_addr = \"{addr}\"\n")
    });
    let config = dir.path().join("zebrad.toml");
    std::fs::write(
        &config,
        format!(
            "[rpc]\nlisten_addr = \"127.0.0.1:0\"\ncookie_dir = {cookie_dir_toml}\n{health_toml}"
        ),
    )
    .expect("write the config");
    let mut child = tokio::process::Command::new(fake_zebrad())
        .arg("-c")
        .arg(&config)
        .arg("start")
        .env("FAKE_ZEBRAD_HEARTBEAT_MS", "60000")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .inherit_none()
        .spawn()
        .expect("fake-zebrad spawns");
    let mut lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
    // The health endpoint opens after the RPC endpoint.
    let rpc = within(async {
        let mut rpc = None;
        loop {
            let line = lines
                .next_line()
                .await
                .expect("stdout is readable")
                .expect("fake-zebrad opened its endpoints before exiting");
            assert!(
                !line.contains("could not bind the health endpoint"),
                "{line}"
            );
            if let Some((_, addr)) = line.split_once("Opened RPC endpoint at ") {
                rpc = Some(addr.trim().parse::<SocketAddr>().expect("a socket address"));
            }
            let open = health.is_none() || line.contains("opened health endpoint at");
            if let Some(rpc) = rpc.filter(|_| open) {
                return rpc;
            }
        }
    })
    .await;
    // Keep draining stdout so the fake never blocks on a full pipe.
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    RunningFake {
        child,
        client: RpcClient::new(rpc, cookie_dir.join(".cookie")),
        health,
        dir,
    }
}

/// Replaces fake-zebrad's control file (`FAKE_ZEBRAD_CONTROL`) at `path` with `text` in one
/// step, so the fake never reads half of it.
pub fn write_control(path: &Path, text: &str) {
    let next = path.with_extension("next");
    std::fs::write(&next, text).expect("write the next control file");
    std::fs::rename(&next, path).expect("replace the control file");
}

/// The status code of `GET path` on the HTTP server at `addr`, such as fake-zebrad's health
/// endpoint.
pub async fn http_status(addr: SocketAddr, path: &str) -> u16 {
    within(async {
        let mut stream = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connects");
        let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n\r\n");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("sends the request");
        let mut answer = String::new();
        stream
            .read_to_string(&mut answer)
            .await
            .expect("reads the answer");
        answer
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("an HTTP status line: {answer:?}"))
    })
    .await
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
/// app's log routing (`launcher_core::logging`) finds the node a line is about.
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
