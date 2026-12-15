//! The `zeal-headless` binary on a temporary config whose nodes are fake-zebrad, picked as files.
//! fake-zebrad is launcher-core's: `cargo test --workspace` builds it beside this binary.
#![cfg(target_os = "linux")]

use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    time::{Duration, Instant},
};

use launcher_core::{alerts::status::url_hash, zeal::BUNDLED_REFUSED};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};

const BIN: &str = env!("CARGO_BIN_EXE_zeal-headless");
/// The webhook in the file, and the one in the environment, which wins. Nothing listens there.
const FILE_URL: &str = "http://127.0.0.1:9/from-the-file";
const ENV_URL: &str = "http://127.0.0.1:9/from-the-environment";

fn fake_zebrad() -> PathBuf {
    let fake = Path::new(BIN).with_file_name("fake-zebrad");
    assert!(
        fake.exists(),
        "build it first: cargo build -p launcher-core --bin fake-zebrad"
    );
    fake
}

/// A temporary data folder and a config with `nodes` fake nodes and a free status port.
struct Setup {
    dir: tempfile::TempDir,
    config: PathBuf,
    port: u16,
}

impl Setup {
    fn new(nodes: usize, extra: &str) -> Self {
        let dir = tempfile::tempdir().expect("the temporary directory can be created");
        // Given, not assigned at start: two instances starting at once could pick the same.
        let ports = free_ports(1 + 4 * nodes);
        let port = ports[0];
        let data = dir.path().join("data");
        let mut text = format!(
            "data_dir = {data:?}\nname = \"bench\"\nstatus_addr = \"127.0.0.1:{port}\"\n\
             {extra}\n[alerts]\nwebhook_url = \"{FILE_URL}\"\n"
        );
        for (index, ports) in ports[1..].chunks(4).enumerate() {
            let [p2p, rpc, metrics, health] = ports else {
                unreachable!("four ports a node")
            };
            text += &format!(
                "[[node]]\nid = \"fake-{index}\"\nkind = \"zebrad\"\nnetwork = \"testnet\"\n\
                 program = {{ file = {:?} }}\n\
                 ports = {{ p2p = {p2p}, rpc = {rpc}, metrics = {metrics}, health = {health} }}\n",
                fake_zebrad()
            );
        }
        let config = dir.path().join("headless.toml");
        fs::write(&config, text).expect("the config can be written");
        Self { dir, config, port }
    }

    fn command(&self, cmd: &str) -> Command {
        let mut command = Command::new(BIN);
        command
            .args([cmd, "--config"])
            .arg(&self.config)
            .env("ZEAL_WEBHOOK_URL", ENV_URL)
            .env("ZEAL_LOG", "info")
            .env_remove("ZEAL_HEARTBEAT_URL");
        command
    }

    fn check(&self) -> Output {
        self.command("check").output().expect("check runs")
    }

    /// `run` with fake-zebrad's `mode`, its stderr in `stderr.log` and systemd's socket at
    /// `notify.sock`.
    fn run(&self, mode: &str) -> (Running, UnixDatagram) {
        let socket = self.dir.path().join("notify.sock");
        let notify = UnixDatagram::bind(&socket).expect("the socket can be bound");
        notify
            .set_read_timeout(Some(Duration::from_secs(60)))
            .expect("a timeout can be set");
        let log = fs::File::create(self.dir.path().join("stderr.log")).expect("a log file");
        let child = (self.command("run").env("NOTIFY_SOCKET", &socket))
            .env("FAKE_ZEBRAD_MODE", mode)
            .stderr(log)
            .spawn()
            .expect("zeal-headless starts");
        (Running(child), notify)
    }

    fn stderr(&self) -> String {
        fs::read_to_string(self.dir.path().join("stderr.log")).unwrap_or_default()
    }

    /// The status and the body of `GET path`.
    fn get(&self, path: &str) -> (String, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).expect("the server listens");
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .expect("the request is sent");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).expect("an answer");
        let (head, body) = answer.split_once("\r\n\r\n").expect("a head and a body");
        let status = head.split(' ').nth(1).unwrap_or_default().to_string();
        (status, body.to_string())
    }

    /// `/status`, once its document satisfies `done`, within a minute.
    fn status_until(&self, done: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let (status, body) = self.get("/status");
            let doc: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            if status == "200" && done(&doc) {
                return doc;
            }
            assert!(Instant::now() < deadline, "{doc}\n{}", self.stderr());
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

/// Distinct free ports: each listener is held until all are bound.
fn free_ports(count: usize) -> Vec<u16> {
    let listeners: Vec<TcpListener> = (0..count)
        .map(|_| TcpListener::bind("127.0.0.1:0").expect("a free port"))
        .collect();
    (listeners.iter())
        .map(|listener| listener.local_addr().expect("bound").port())
        .collect()
}

/// A zeal-headless, killed if the test ends before it exits.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The next datagram systemd would get.
fn next(notify: &UnixDatagram) -> String {
    let mut buf = [0; 64];
    let len = notify.recv(&mut buf).expect("a datagram within a minute");
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// Waits up to `limit` for `child` to exit; kills it past that.
fn wait(Running(child): &mut Running, limit: Duration) -> ExitStatus {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().expect("the child can be waited for") {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("did not exit within {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn sigterm(Running(child): &Running) {
    let pid = i32::try_from(child.id()).expect("a pid fits in a pid_t");
    kill(Pid::from_raw(pid), Signal::SIGTERM).expect("the signal is sent");
}

#[test]
fn check_prints_the_plan_and_refuses_a_mistake() {
    let setup = Setup::new(2, "");
    let plan = setup.check();
    let stdout = String::from_utf8_lossy(&plan.stdout);
    assert!(plan.status.success(), "{plan:?}");
    for line in [
        "fake-0: zebrad on",
        "fake-1: zebrad on",
        "TimeoutStopSec=100",
    ] {
        assert!(stdout.contains(line), "{line}:\n{stdout}");
    }
    // The environment's webhook wins over the file's, and neither URL is shown.
    assert!(stdout.contains(&format!("webhook_url   sha256 {}", url_hash(ENV_URL))));
    assert!(!stdout.contains(&url_hash(FILE_URL)) && !stdout.contains("127.0.0.1:9/"));

    for (extra, said) in [
        ("colour = \"blue\"", "unknown field `colour`"),
        ("[releases]\nkeep = 0", "keep must be 1 to 10"),
        (
            "[[node]]\nid = \"old\"\nkind = \"zebrad\"\nnetwork = \"mainnet\"\nprogram = { bundled = \"stable\" }",
            BUNDLED_REFUSED,
        ),
    ] {
        let refused = Setup::new(0, extra).check();
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(2), "{extra}: {stderr}");
        assert!(stderr.contains(said), "{extra}: {stderr}");
    }
}

#[test]
fn runs_two_nodes_under_systemd_and_stops_them_on_sigterm() {
    let setup = Setup::new(2, "");
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    assert_eq!(next(&notify), "WATCHDOG=1", "an Alerts tick");

    // Both nodes run, and the webhook is the environment's.
    let doc = setup.status_until(|doc| {
        let nodes = doc["nodes"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        nodes.len() == 2 && nodes.iter().all(|node| node["state"] == "running")
    });
    let hash = setup.status_until(|doc| doc["zeal"]["webhook"]["url_hash"].is_string());
    assert_eq!(
        hash["zeal"]["webhook"]["url_hash"],
        url_hash(ENV_URL),
        "{doc}"
    );
    assert_eq!(doc["zeal"]["mode"], "headless");
    assert_eq!(setup.get("/healthz"), ("200".into(), "ok".into()));

    // A second instance on the same data folder is refused.
    let second = setup.command("run").stderr(Stdio::null()).spawn();
    let mut second = Running(second.expect("a second zeal-headless starts"));
    assert_eq!(wait(&mut second, Duration::from_secs(30)).code(), Some(3));

    sigterm(&child);
    let mut said = next(&notify);
    while said == "WATCHDOG=1" {
        said = next(&notify);
    }
    assert_eq!(said, "STOPPING=1");
    let status = wait(&mut child, Duration::from_secs(100));
    assert_eq!(status.code(), Some(0), "{}", setup.stderr());
    for id in ["fake-0", "fake-1"] {
        let log = setup
            .dir
            .path()
            .join("data/nodes")
            .join(id)
            .join("zebrad.log");
        let log = fs::read_to_string(&log).unwrap_or_default();
        assert!(
            log.contains("received SIGTERM, starting shutdown"),
            "{id}:\n{log}"
        );
    }
}

#[test]
fn an_empty_node_list_starts_and_stops() {
    let setup = Setup::new(0, "");
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let doc = setup.status_until(|doc| doc["nodes"].is_array());
    assert_eq!(doc["nodes"], serde_json::json!([]));
    sigterm(&child);
    assert_eq!(
        wait(&mut child, Duration::from_secs(60)).code(),
        Some(0),
        "{}",
        setup.stderr()
    );
}

#[test]
fn a_second_signal_kills_the_nodes() {
    let setup = Setup::new(1, "");
    let (mut child, notify) = setup.run("hang-on-signal");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    setup.status_until(|doc| doc["nodes"][0]["state"] == "running");
    let pidfile = setup.dir.path().join("data/nodes/fake-0/zebrad.pid");
    let pid = fs::read_to_string(pidfile).expect("the node's pid file");
    let pid = pid.lines().next().unwrap_or_default().to_string();
    sigterm(&child);
    while next(&notify) != "STOPPING=1" {}
    // The node ignores SIGTERM: without a second signal its stop would take a minute.
    sigterm(&child);
    let status = wait(&mut child, Duration::from_secs(10));
    assert_eq!(status.code(), Some(1), "{}", setup.stderr());
    let deadline = Instant::now() + Duration::from_secs(10);
    // Gone, or a zombie until the reaper takes it.
    while fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        !stat
            .rsplit(") ")
            .next()
            .is_some_and(|rest| rest.starts_with('Z'))
    }) {
        assert!(Instant::now() < deadline, "the node {pid} still runs");
        std::thread::sleep(Duration::from_millis(100));
    }
}
