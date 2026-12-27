//! The `zeal-headless` binary on a temporary config whose nodes are fake-zebrad, picked as files,
//! with a local HTTP sink as its webhook and heartbeat where a test needs one.
//! fake-zebrad is launcher-core's: `cargo test --workspace` builds it beside this binary.
#![cfg(target_os = "linux")]

use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::{fs::PermissionsExt, net::UnixDatagram},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    time::{Duration, Instant},
};

use launcher_core::{alerts::status::url_hash, zeal::BUNDLED_REFUSED};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use sha2::{Digest, Sha256};

/// launcher-core's test-port allocator: the same range and blocks as its test binaries, which
/// run meanwhile, and the same probe as a node's P2P port (`port_refusal`), on every address.
#[path = "../../launcher-core/tests/support/ports.rs"]
mod ports;

use ports::free_ports;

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

/// The `[[node]]` table of `fake-<index>` on `ports`: P2P, RPC, metrics and health.
fn node(index: usize, ports: &[u16]) -> String {
    let [p2p, rpc, metrics, health] = ports else {
        unreachable!("four ports a node")
    };
    format!(
        "[[node]]\nid = \"fake-{index}\"\nkind = \"zebrad\"\nnetwork = \"testnet\"\n\
         program = {{ file = {:?} }}\n\
         ports = {{ p2p = {p2p}, rpc = {rpc}, metrics = {metrics}, health = {health} }}\n",
        fake_zebrad()
    )
}

/// A temporary data folder and a config with `nodes` fake nodes and a free status port.
struct Setup {
    dir: tempfile::TempDir,
    config: PathBuf,
    port: u16,
    /// `$ZEAL_WEBHOOK_URL`.
    webhook: String,
}

impl Setup {
    fn new(nodes: usize, extra: &str) -> Self {
        let dir = tempfile::tempdir().expect("the temporary directory can be created");
        // Given, not assigned at start: two instances starting at once could pick the same.
        let ports = free_ports(1 + 4 * nodes);
        let config = dir.path().join("headless.toml");
        let webhook = ENV_URL.to_string();
        let setup = Self {
            dir,
            config,
            port: ports[0],
            webhook,
        };
        let nodes = ports[1..].chunks(4).enumerate();
        let nodes: String = nodes.map(|(index, ports)| node(index, ports)).collect();
        setup.write(&format!(
            "{extra}\n[alerts]\nwebhook_url = \"{FILE_URL}\"\n{nodes}"
        ));
        setup
    }

    /// Writes the config: the data folder, the name and the status address, then `rest`.
    fn write(&self, rest: &str) {
        let data = self.dir.path().join("data");
        let port = self.port;
        let text = format!(
            "data_dir = {data:?}\nname = \"bench\"\nstatus_addr = \"127.0.0.1:{port}\"\n{rest}"
        );
        fs::write(&self.config, text).expect("the config can be written");
    }

    fn command(&self, cmd: &str) -> Command {
        let mut command = Command::new(BIN);
        command
            .args([cmd, "--config"])
            .arg(&self.config)
            .env("ZEAL_WEBHOOK_URL", &self.webhook)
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
        self.run_with(mode, &[])
    }

    /// [`Self::run`] with `env` in the environment too.
    fn run_with(&self, mode: &str, env: &[(&str, &str)]) -> (Running, UnixDatagram) {
        let socket = self.dir.path().join("notify.sock");
        let notify = UnixDatagram::bind(&socket).expect("the socket can be bound");
        notify
            .set_read_timeout(Some(Duration::from_secs(60)))
            .expect("a timeout can be set");
        let log = fs::File::create(self.dir.path().join("stderr.log")).expect("a log file");
        let child = (self.command("run").env("NOTIFY_SOCKET", &socket))
            .env("FAKE_ZEBRAD_MODE", mode)
            .envs(env.iter().copied())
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
        "follow        off",
        "perf          as launcher.json has it",
        "map           crawl as launcher.json has it, geoip off",
        "TimeoutStopSec=110",
    ] {
        assert!(stdout.contains(line), "{line}:\n{stdout}");
    }
    // Follow mode: each kind once, the default free space where the file gives none.
    let follow = "[releases]\nfollow = [\"zakura\", \"zebrad\", \"zakura\"]\n\
                  follow_network = \"testnet\"\nfollow_min_free_gb = { zebrad = 300 }";
    let plan = Setup::new(2, follow).check();
    let stdout = String::from_utf8_lossy(&plan.stdout);
    assert!(plan.status.success(), "{plan:?}");
    let line = "follow        zebrad (needs 300 GB free), zakura (needs 40 GB free) on testnet, \
                Zakura pruned";
    assert!(stdout.contains(line), "{stdout}");
    // A baseline names a node of its network, or one follow mode may make there.
    let follow = "[releases]\nfollow = [\"zakura\"]\nfollow_network = \"mainnet\"\n\
                  [perf]\nbaseline = { mainnet = \"zakura-v1-9-1\" }";
    let plan = Setup::new(0, follow).check();
    let stdout = String::from_utf8_lossy(&plan.stdout);
    assert!(plan.status.success(), "{plan:?}");
    let line = "perf          on, baseline mainnet zakura-v1-9-1";
    assert!(stdout.contains(line), "{stdout}");
    for (baseline, said) in [
        (
            "mainnet = \"fake-0\"",
            "baseline mainnet \"fake-0\" names no node on mainnet",
        ),
        (
            "testnet = \"fake-9\"",
            "baseline testnet \"fake-9\" names no node on testnet",
        ),
    ] {
        let refused = Setup::new(2, &format!("[perf]\nbaseline = {{ {baseline} }}")).check();
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(2), "{baseline}: {stderr}");
        assert!(stderr.contains(said), "{baseline}: {stderr}");
    }
    let perf = "[perf]\nenabled = false\nbaseline = { testnet = \"fake-0\" }";
    let plan = Setup::new(2, perf).check();
    let stdout = String::from_utf8_lossy(&plan.stdout);
    assert!(plan.status.success(), "{plan:?}");
    let line = "perf          off, baseline testnet fake-0";
    assert!(stdout.contains(line), "{stdout}");
    let plan = Setup::new(2, "[map]\ncrawl = true\ngeoip = true").check();
    let stdout = String::from_utf8_lossy(&plan.stdout);
    assert!(plan.status.success(), "{plan:?}");
    let line = "map           crawl on, geoip on";
    assert!(stdout.contains(line), "{stdout}");
    // The environment's webhook wins over the file's, and neither URL is shown.
    assert!(stdout.contains(&format!("webhook_url   sha256 {}", url_hash(ENV_URL))));
    assert!(!stdout.contains(&url_hash(FILE_URL)) && !stdout.contains("127.0.0.1:9/"));

    for (extra, said) in [
        ("colour = \"blue\"", "unknown field `colour`"),
        ("[releases]\nkeep = 0", "keep must be 1 to 10"),
        (
            "[releases]\nkeep = 5\nfollow = [\"zebrad\", \"zakura\"]",
            "at most 8 nodes, [releases] keep times the kinds followed included",
        ),
        (
            "[releases]\nfollow_min_free_gb = { zakura = 1000001 }",
            "follow_min_free_gb must be at most 1000000",
        ),
        (
            "[perf]\nbaseline = { regtest = \"fake-0\" }",
            "unknown field `regtest`",
        ),
        ("[perf]\nenabled = 1", "expected a boolean"),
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
fn a_config_error_names_the_line_but_never_a_url() {
    let setup = Setup::new(0, "");
    // The [alerts] table is on line 4, after data_dir, name and status_addr.
    for (alerts, said) in [
        (
            "webhook = \"http://127.0.0.1:9/secret\"",
            "line 5, column 1: unknown field `webhook`",
        ),
        (
            "heartbeat_url = \"http://127.0.0.1:9/secret",
            "line 5, column",
        ),
        (
            "digest = \"http://127.0.0.1:9/secret\"",
            "line 5, column 10: invalid type: string \"<url>\", expected a boolean",
        ),
    ] {
        setup.write(&format!("[alerts]\n{alerts}\n"));
        let refused = setup.check();
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(2), "{alerts}: {stderr}");
        assert!(stderr.contains(said), "{alerts}: {stderr}");
        assert!(!stderr.contains("secret"), "{alerts}: {stderr}");
    }
    // The environment's URLs are refused as the file's are, though they are never saved.
    setup.write("");
    for (key, url) in [
        ("ZEAL_WEBHOOK_URL", "https://hooks.example.com:99999/secret"),
        ("ZEAL_HEARTBEAT_URL", "http://:8080/secret"),
    ] {
        let refused = setup.command("check").env(key, url).output();
        let refused = refused.expect("check runs");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(2), "{url}: {stderr}");
        assert!(stderr.contains("webhook and heartbeat URLs"), "{stderr}");
        assert!(!stderr.contains("secret"), "{url}: {stderr}");
    }
}

#[test]
fn check_refuses_what_launcher_json_would_refuse() {
    let setup = Setup::new(1, "");
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    sigterm(&child);
    let status = wait(&mut child, Duration::from_secs(100));
    assert_eq!(status.code(), Some(0), "{}", setup.stderr());
    let plan = setup.check();
    let stdout = String::from_utf8_lossy(&plan.stdout);
    assert!(plan.status.success(), "{plan:?}");
    assert!(
        stdout.contains("launcher.json takes the config"),
        "{stdout}"
    );

    // fake-0 moves to Mainnet, which a saved node never does: a start would exit 2.
    let text = fs::read_to_string(&setup.config).expect("the config");
    fs::write(&setup.config, text.replace("testnet", "mainnet")).expect("the config is written");
    let refused = setup.check();
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("node fake-0: launcher.json has it"),
        "{stderr}"
    );
}

/// `sha256:` and the 64 lowercase hex digits of `token`'s sha256, as `headless.toml` holds it.
fn token_hash(token: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(token))
}

/// The `stdout` and `stderr` of `output`, as text.
fn texts(output: &Output) -> (String, String) {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    (text(&output.stdout), text(&output.stderr))
}

#[test]
fn check_prints_the_web_line_and_refuses_a_bad_web_table() {
    let off = "web: off until admin_token is set: run `zeal-headless token admin`";
    let setup = Setup::new(0, "");
    let plan = setup.check();
    let (stdout, stderr) = texts(&plan);
    assert!(plan.status.success(), "{plan:?}");
    let line = "web           http://127.0.0.1:9901/, admin token not set, viewer token not set";
    assert!(stdout.contains(line), "{stdout}");
    assert!(stderr.contains(off), "{stderr}");

    // Both tokens set: the line says so, and shows neither hash.
    let (admin, viewer) = (token_hash("zeal_a_x"), token_hash("zeal_v_y"));
    let web = format!(
        "[web]\nlisten = \"[::1]:9911\"\nadmin_token = \"{admin}\"\nviewer_token = \"{viewer}\""
    );
    setup.write(&web);
    let plan = setup.check();
    let (stdout, stderr) = texts(&plan);
    assert!(plan.status.success(), "{plan:?}");
    let line = "web           http://[::1]:9911/, admin token set, viewer token set";
    assert!(stdout.contains(line), "{stdout}");
    assert!(!stderr.contains(off), "{stderr}");
    for hash in [&admin, &viewer] {
        let hex = &hash[7..15];
        assert!(
            !stdout.contains(hex) && !stderr.contains(hex),
            "{stdout}{stderr}"
        );
    }
    setup.write("[web]\nlisten = \"\"");
    let plan = setup.check();
    let (stdout, stderr) = texts(&plan);
    assert!(stdout.contains("web           off\n"), "{stdout}");
    assert!(!stderr.contains(off), "{stderr}");

    let port = setup.port;
    for (web, said) in [
        (
            format!("listen = \"127.0.0.1:{port}\""),
            "[web] listen must differ from status_addr",
        ),
        (
            "listen = \"9901\"".into(),
            "[web] listen \"9901\" is not an address and port",
        ),
        (
            format!("admin_token = \"sha256:{}\"", admin[7..].to_uppercase()),
            "[web] admin_token and viewer_token must be",
        ),
        // The token itself, where its hash goes, is refused without being shown.
        (
            "viewer_token = \"zeal_v_y\"".into(),
            "[web] admin_token and viewer_token must be",
        ),
        (
            format!("admin_token = \"{}\"", &admin[..70]),
            "[web] admin_token and viewer_token must be",
        ),
        (
            format!("admin_token = \"{admin}\"\nviewer_token = \"{admin}\""),
            "[web] viewer_token must differ from admin_token",
        ),
        ("token = \"x\"".into(), "unknown field `token`"),
    ] {
        setup.write(&format!("[web]\n{web}\n"));
        let refused = setup.check();
        let (_, stderr) = texts(&refused);
        assert_eq!(refused.status.code(), Some(2), "{web}: {stderr}");
        assert!(stderr.contains(said), "{web}: {stderr}");
        assert!(!stderr.contains(&admin[7..15]), "{web}: {stderr}");
        assert!(!stderr.contains("zeal_v_y"), "{web}: {stderr}");
    }
}

/// launcher.json's status address is state, not config: `check` only warns when `listen` is
/// the same. So it does for a plain-HTTP `listen` beyond loopback, and for a config that group
/// or others may write.
#[test]
fn check_warns_of_a_shared_address_a_public_listen_and_a_loose_config() {
    let setup = Setup::new(0, "");
    // No status_addr in the file: a fresh data folder's launcher.json serves at 127.0.0.1:9900.
    let data = setup.dir.path().join("data");
    let text = format!("data_dir = {data:?}\n[web]\nlisten = \"127.0.0.1:9900\"\n");
    fs::write(&setup.config, text).expect("the config can be written");
    let plan = setup.check();
    let (_, stderr) = texts(&plan);
    assert!(plan.status.success(), "{plan:?}");
    let shared = "web: [web] listen is launcher.json's status_addr too";
    assert!(stderr.contains(shared), "{stderr}");

    setup.write("[web]\nlisten = \"0.0.0.0:9901\"\n");
    let plan = setup.check();
    let (_, stderr) = texts(&plan);
    assert!(plan.status.success(), "{plan:?}");
    let firewall = "web: plain HTTP between the proxy and Zeal: let only the proxy's address \
                    reach [web] listen in the firewall";
    assert!(stderr.contains(firewall), "{stderr}");
    assert!(!stderr.contains(shared), "{stderr}");

    setup.write("");
    let loose = "or its folder can be written by group or others";
    let mode = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("the mode is set");
    };
    for (file, folder, warned) in [
        (0o644, 0o700, false),
        (0o664, 0o700, true),
        (0o600, 0o775, true),
        (0o600, 0o755, false),
    ] {
        mode(&setup.config, file);
        mode(setup.dir.path(), folder);
        let plan = setup.check();
        let (_, stderr) = texts(&plan);
        assert!(plan.status.success(), "{plan:?}");
        assert_eq!(
            stderr.contains(loose),
            warned,
            "{file:o} {folder:o}: {stderr}"
        );
    }
}

#[test]
fn token_prints_a_new_token_and_its_hash_line_and_writes_no_file() {
    let dir = tempfile::tempdir().expect("the temporary directory can be created");
    let token = |args: &[&str]| {
        Command::new(BIN)
            .args(args)
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .env("ZEAL_CONFIG", dir.path().join("headless.toml"))
            .output()
            .expect("token runs")
    };
    let mut seen = Vec::new();
    for (role, prefix, key) in [
        ("admin", "zeal_a_", "admin_token"),
        ("viewer", "zeal_v_", "viewer_token"),
        ("admin", "zeal_a_", "admin_token"),
    ] {
        let made = token(&["token", role]);
        let (stdout, stderr) = texts(&made);
        assert!(made.status.success(), "{stderr}");
        let lines: Vec<_> = stdout.lines().collect();
        let [token, line] = lines[..] else {
            panic!("a token and a line: {stdout}");
        };
        assert_eq!(token.len(), 50, "{token}");
        let url_safe = |c: char| c.is_ascii_alphanumeric() || "-_".contains(c);
        let random = token.strip_prefix(prefix).expect("the role's prefix");
        assert!(random.chars().all(url_safe), "{token}");
        assert_eq!(line, format!("{key} = \"{}\"", token_hash(token)));
        assert!(!seen.contains(&token.to_string()), "a new token each time");
        seen.push(token.to_string());
    }
    let files = fs::read_dir(dir.path()).expect("the folder can be read");
    assert_eq!(files.count(), 0, "token writes no file");
    for args in [
        &["token"][..],
        &["token", "root"],
        &["token", "admin", "viewer"],
    ] {
        let refused = token(args);
        assert_eq!(refused.status.code(), Some(2), "{args:?}");
        assert!(refused.stdout.is_empty(), "{args:?}");
    }
}

/// A launcher.json from a newer Zeal is no failure a restart mends: exit 2, which the unit's
/// `RestartPreventExitStatus` names, not 1 every 30 s.
#[test]
fn a_launcher_json_from_a_newer_zeal_exits_2() {
    let setup = Setup::new(0, "");
    let data = setup.dir.path().join("data");
    fs::create_dir_all(&data).expect("the data folder can be created");
    let newer = r#"{"schema_version": 1000000}"#;
    fs::write(data.join("launcher.json"), newer).expect("launcher.json can be written");
    assert_eq!(setup.check().status.code(), Some(2));
    let (mut child, _notify) = setup.run("ok");
    let status = wait(&mut child, Duration::from_secs(60));
    assert_eq!(status.code(), Some(2), "{}", setup.stderr());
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
fn the_environments_webhook_is_never_saved() {
    let mut setup = Setup::new(0, "");
    // No [alerts]: launcher.json keeps its URLs.
    setup.write("");
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let doc = setup.status_until(|doc| doc["zeal"]["webhook"]["url_hash"].is_string());
    assert_eq!(doc["zeal"]["webhook"]["url_hash"], url_hash(ENV_URL));
    sigterm(&child);
    assert_eq!(wait(&mut child, Duration::from_secs(60)).code(), Some(0));
    let saved = fs::read_to_string(setup.dir.path().join("data/launcher.json"));
    let saved = saved.expect("launcher.json is written at the start");
    assert!(!saved.contains(ENV_URL), "{saved:?}");

    // The variable gone, so is the webhook: after two ticks the Notifier has spoken.
    setup.webhook = String::new();
    fs::remove_file(setup.dir.path().join("notify.sock")).expect("the old socket");
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    assert_eq!([next(&notify), next(&notify)], ["WATCHDOG=1", "WATCHDOG=1"]);
    let doc = setup.status_until(|doc| doc["nodes"].is_array());
    assert!(doc["zeal"]["webhook"].is_null(), "{doc}");
    sigterm(&child);
    assert_eq!(wait(&mut child, Duration::from_secs(60)).code(), Some(0));
}

/// A node the file drops between two runs leaves launcher.json before the registry reads it, and
/// the alerts' state forgets it too, as a reload's removal does: no key of it stays open.
#[test]
fn a_node_the_file_dropped_while_stopped_is_forgotten_by_the_alerts() {
    let setup = Setup::new(2, "");
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    sigterm(&child);
    assert_eq!(wait(&mut child, Duration::from_secs(100)).code(), Some(0));
    let saved = setup.dir.path().join("data/zeal/alerts.json");
    let state =
        r#"{"version":1,"rules":{"open":["stalled/fake-1"],"sync":{"fake-1":{}}},"recent":[]}"#;
    fs::write(&saved, state).expect("alerts.json can be written");
    let text = fs::read_to_string(&setup.config).expect("the config");
    let kept: Vec<&str> = (text.split("[[node]]"))
        .filter(|table| !table.contains("\"fake-1\""))
        .collect();
    fs::write(&setup.config, kept.join("[[node]]")).expect("the config is written");
    fs::remove_file(setup.dir.path().join("notify.sock")).expect("the old socket");

    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let json = fs::read_to_string(&saved).expect("alerts.json");
        let doc: serde_json::Value = serde_json::from_str(&json).expect("alerts.json is JSON");
        if !doc["rules"].to_string().contains("fake-1") {
            break;
        }
        assert!(Instant::now() < deadline, "fake-1 is still in {json}");
        std::thread::sleep(Duration::from_millis(200));
    }
    sigterm(&child);
    assert_eq!(wait(&mut child, Duration::from_secs(100)).code(), Some(0));
}

#[test]
fn an_empty_node_list_starts_and_stops() {
    let setup = Setup::new(0, "");
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let doc = setup.status_until(|doc| doc["nodes"].is_array());
    assert_eq!(doc["nodes"], serde_json::json!([]));
    // The warnings `check` prints are logged at the start too.
    let off = "web: off until admin_token is set: run `zeal-headless token admin`";
    assert!(setup.stderr().contains(off), "{}", setup.stderr());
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

/// A local HTTP sink that answers 200 to every request: its base URL, and each request's method
/// and body.
fn sink() -> (String, std::sync::mpsc::Receiver<(String, String)>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let url = format!("http://{}", listener.local_addr().expect("bound"));
    let (tx, got) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().filter_map(Result::ok) {
            let (mut bytes, mut buf) = (Vec::new(), [0; 4096]);
            let (head, body) = loop {
                let read = stream.read(&mut buf).unwrap_or(0);
                if read == 0 {
                    break (String::new(), String::new());
                }
                bytes.extend_from_slice(&buf[..read]);
                let text = String::from_utf8_lossy(&bytes).into_owned();
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                let len = (head.lines())
                    .find_map(|l| {
                        l.to_lowercase()
                            .strip_prefix("content-length:")?
                            .trim()
                            .parse()
                            .ok()
                    })
                    .unwrap_or(0);
                if body.len() >= len {
                    break (head.to_string(), body.to_string());
                }
            };
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let method = head.split(' ').next().unwrap_or_default().to_string();
            let _ = tx.send((method, body));
        }
    });
    (url, got)
}

/// Each node of the status document: its id and state.
fn states(doc: &serde_json::Value) -> Vec<(String, String)> {
    let nodes = doc["nodes"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let field =
        |node: &serde_json::Value, key: &str| node[key].as_str().unwrap_or_default().to_string();
    nodes
        .iter()
        .map(|node| (field(node, "id"), field(node, "state")))
        .collect()
}

impl Setup {
    /// The pid in the node's pid file, if it has one.
    fn pid(&self, id: &str) -> Option<String> {
        let file = self
            .dir
            .path()
            .join("data/nodes")
            .join(id)
            .join("zebrad.pid");
        let pid = fs::read_to_string(file).ok()?;
        pid.lines().next().map(str::to_string)
    }

    /// `launcher.json`'s node list.
    fn saved_nodes(&self) -> Vec<serde_json::Value> {
        let saved = fs::read_to_string(self.dir.path().join("data/launcher.json"));
        let saved: serde_json::Value = serde_json::from_str(&saved.expect("saved")).expect("json");
        saved["nodes"].as_array().cloned().unwrap_or_default()
    }
}

fn sighup(Running(child): &Running) {
    let pid = i32::try_from(child.id()).expect("a pid fits in a pid_t");
    kill(Pid::from_raw(pid), Signal::SIGHUP).expect("the signal is sent");
}

#[test]
fn sighup_reconciles_the_nodes_and_the_alerts_and_keeps_them_on_a_bad_config() {
    let (url, posts) = sink();
    let mut setup = Setup::new(2, "");
    setup.webhook = format!("{url}/hook");
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let running = |id: &str| (id.to_string(), "running".to_string());
    setup.status_until(|doc| states(doc) == [running("fake-0"), running("fake-1")]);
    let before = setup.pid("fake-0").expect("fake-0 runs");

    // fake-0 on new ports, fake-1 dropped, fake-2 added, and fake-3 added on an RPC port this
    // test holds, so it gives up at once and its GAVE UP goes out, now as JSON.
    let held = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let ports = free_ports(12);
    let fake3 = [
        ports[8],
        held.local_addr().expect("bound").port(),
        ports[10],
        ports[11],
    ];
    let nodes = node(0, &ports[..4]) + &node(2, &ports[4..8]) + &node(3, &fake3);
    setup.write(&format!("[alerts]\nwebhook_format = \"json\"\n{nodes}"));
    sighup(&child);
    setup.status_until(|doc| {
        let states = states(doc);
        let failed = |(id, state): &(String, String)| id == "fake-3" && state.starts_with("failed");
        states.len() == 3
            && states.contains(&running("fake-0"))
            && states.contains(&running("fake-2"))
            && states.iter().any(failed)
            && setup.pid("fake-0").is_some_and(|pid| pid != before)
    });
    // fake-1's folder stays; fake-0 runs on its new ports.
    assert!(setup.dir.path().join("data/nodes/fake-1").is_dir());
    let saved = setup.saved_nodes();
    let fake0 = saved
        .iter()
        .find(|node| node["id"] == "fake-0")
        .expect("fake-0 saved");
    let saved: Vec<_> = (fake0["ports"].as_array().expect("ports").iter())
        .map(|port| port["port"].clone())
        .collect();
    assert!(
        ports[..4]
            .iter()
            .all(|port| saved.contains(&(*port).into())),
        "{fake0}"
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    let gave_up = loop {
        let (method, body) = posts.recv_timeout(Duration::from_secs(60)).expect("a POST");
        let body: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        if method == "POST" && body["alert"]["kind"] == "gave_up" {
            break body;
        }
        assert!(Instant::now() < deadline, "no GAVE UP as JSON");
    };
    assert_eq!(gave_up["zeal"], "bench");
    assert_eq!(gave_up["alert"]["node"], "fake-3");

    let logged = |text: &str| {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !setup.stderr().contains(text) {
            assert!(Instant::now() < deadline, "{}", setup.stderr());
            std::thread::sleep(Duration::from_millis(200));
        }
    };

    // Each reload that applies says so once done; the first one's line is in before the next.
    let done = "SIGHUP: config applied";
    logged(done);
    let applies = || setup.stderr().matches(done).count();

    // A config that does not parse changes nothing.
    setup.write("colour = \"blue\"\n");
    sighup(&child);
    logged("unknown field `colour`");
    assert_eq!(states(&setup.status_until(|_| true)).len(), 3);

    // Nor does one whose `[perf]` baseline names no node, which `check` refuses: none of it
    // goes live, not even the removal of every node (review wave R53).
    setup.write("[perf]\nbaseline = { mainnet = \"typo\" }\n");
    sighup(&child);
    logged("names no node on mainnet");
    assert_eq!(states(&setup.status_until(|_| true)).len(), 3);

    // A file with no node left removes them all, their folders kept. Its new `[web] listen`
    // waits for no restart: with no admin token, the website is off before and after.
    let applied = |text: &str| {
        let before = applies();
        setup.write(text);
        sighup(&child);
        let deadline = Instant::now() + Duration::from_secs(30);
        while applies() == before {
            assert!(Instant::now() < deadline, "{}", setup.stderr());
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    applied("[web]\nlisten = \"\"\n");
    setup.status_until(|doc| states(doc).is_empty());
    let restart = "waits for a restart";
    assert!(!setup.stderr().contains(restart), "{}", setup.stderr());
    for id in ["fake-0", "fake-2", "fake-3"] {
        assert!(
            setup.dir.path().join("data/nodes").join(id).is_dir(),
            "{id}"
        );
    }

    // A first admin token waits for a restart: the website binds at the start only.
    let admin = token_hash("zeal_a_x");
    let waits = "a new name, status_addr, revive, [releases], [map] geoip, [web] listen, or an \
                 admin_token added or removed, waits for a restart";
    let warned = || setup.stderr().matches(waits).count();
    applied(&format!("[web]\nadmin_token = \"{admin}\"\n"));
    assert_eq!(warned(), 1, "{}", setup.stderr());
    // The warnings compare with what runs, not with the file applied last (review wave R54):
    // the token, still not served, waits again; taken out again, it waits for nothing.
    applied(&format!(
        "[alerts]\nwebhook_format = \"json\"\n[web]\nadmin_token = \"{admin}\"\n"
    ));
    assert_eq!(warned(), 2, "{}", setup.stderr());
    applied("[web]\nlisten = \"\"\n");
    assert_eq!(warned(), 2, "{}", setup.stderr());
    drop(held);
    sigterm(&child);
    assert_eq!(
        wait(&mut child, Duration::from_secs(100)).code(),
        Some(0),
        "{}",
        setup.stderr()
    );
}

#[test]
fn sighup_moves_ports_between_nodes_in_one_reload() {
    let setup = Setup::new(0, "");
    let (a, b, c) = {
        let ports = free_ports(12);
        let mut chunks = ports.chunks(4).map(<[u16]>::to_vec);
        let mut next = || chunks.next().expect("four ports each");
        (next(), next(), next())
    };
    setup.write(&node(0, &a));
    // Each fake holds its ports for 3 s once told to stop, as a zebrad shutting down does.
    let (mut child, notify) = setup.run_with("ok", &[("FAKE_ZEBRAD_STOP_DELAY_MS", "3000")]);
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let running = |id: &str| (id.to_string(), "running".to_string());
    let both = [running("fake-0"), running("fake-1")];
    setup.status_until(|doc| states(doc) == [running("fake-0")]);

    // fake-0 moves to b, and the new fake-1 takes fake-0's a.
    let before = setup.pid("fake-0").expect("fake-0 runs");
    setup.write(&(node(0, &b) + &node(1, &a)));
    sighup(&child);
    setup.status_until(|doc| {
        states(doc) == both && setup.pid("fake-0").is_some_and(|pid| pid != before)
    });

    // fake-0, first in the list, takes fake-1's a, which fake-1 leaves for c.
    let before = [setup.pid("fake-0"), setup.pid("fake-1")];
    setup.write(&(node(0, &a) + &node(1, &c)));
    sighup(&child);
    let new_pid =
        |id: &str, old: &Option<String>| setup.pid(id).is_some_and(|pid| Some(pid) != *old);
    setup.status_until(|doc| {
        states(doc) == both && new_pid("fake-0", &before[0]) && new_pid("fake-1", &before[1])
    });
    let saved: Vec<Vec<u16>> = (setup.saved_nodes().iter())
        .map(|node| {
            let ports = node["ports"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            let port = |port: &serde_json::Value| port["port"].as_u64().unwrap_or_default();
            (ports.iter().map(port))
                .filter_map(|port| u16::try_from(port).ok())
                .collect()
        })
        .collect();
    let sorted = |mut ports: Vec<u16>| {
        ports.sort_unstable();
        ports
    };
    assert_eq!(
        saved.into_iter().map(sorted).collect::<Vec<_>>(),
        [sorted(a), sorted(c)],
        "{}",
        setup.stderr()
    );
    sigterm(&child);
    assert_eq!(
        wait(&mut child, Duration::from_secs(100)).code(),
        Some(0),
        "{}",
        setup.stderr()
    );
}

/// Sweep 5's W22: a reload that changes a stopped node's ports or program saves them, and the
/// node stays stopped: the change restarts only a node that runs.
#[test]
fn sighup_leaves_a_stopped_node_stopped_when_its_ports_or_program_change() {
    let setup = Setup::new(0, "");
    let ports = free_ports(13);
    let port = ports[0];
    let (admin, _, web) = web_table(port);
    let (a, b) = (&ports[1..5], &ports[5..9]);
    setup.write(&format!("{web}{}{}", node(0, a), node(1, b)));
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let state = |phase: &str| {
        let both = ["fake-0", "fake-1"].map(|id| (id.to_string(), phase.to_string()));
        move |doc: &serde_json::Value| states(doc) == both
    };
    setup.status_until(state("running"));
    let cookie = signed_in(port, &admin);
    for id in ["fake-0", "fake-1"] {
        let body = serde_json::json!({ "node": id }).to_string();
        let (status, body) = invoke(port, &cookie, "stop_node", &body);
        assert_eq!(status, "200", "{body}");
    }
    setup.status_until(state("stopped"));

    // fake-0 moves to new ports, and fake-1 runs a copy of the program.
    let copy = setup.dir.path().join("fake-zebrad-copy");
    fs::copy(fake_zebrad(), &copy).expect("the program can be copied");
    let fake1 = node(1, b).replace(&format!("{:?}", fake_zebrad()), &format!("{copy:?}"));
    setup.write(&format!("{web}{}{fake1}", node(0, &ports[9..])));
    sighup(&child);
    let new_port = serde_json::json!(ports[9]);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let saved = setup.saved_nodes();
        let saved = |id: &str| saved.iter().find(|node| node["id"] == id).cloned();
        let moved = saved("fake-0").is_some_and(|node| {
            let ports = node["ports"].as_array().cloned().unwrap_or_default();
            ports.iter().any(|p| p["port"] == new_port)
        });
        let copied = saved("fake-1")
            .is_some_and(|node| node["program"]["path"] == *copy.to_str().expect("utf-8"));
        if moved && copied {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{:?}\n{}",
            setup.saved_nodes(),
            setup.stderr()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    // The reload saved its changes, and any start it makes is under way once it says it is done.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !setup.stderr().contains("SIGHUP: config applied") {
        assert!(Instant::now() < deadline, "{}", setup.stderr());
        std::thread::sleep(Duration::from_millis(200));
    }
    for id in ["fake-0", "fake-1"] {
        let body = serde_json::json!({ "node": id }).to_string();
        let (status, body) = invoke(port, &cookie, "get_status", &body);
        let doc: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        let phase = &doc["phase"]["phase"];
        assert_eq!(
            (status.as_str(), phase),
            ("200", &"stopped".into()),
            "{id}: {body}"
        );
    }
    sigterm(&child);
    assert_eq!(
        wait(&mut child, Duration::from_secs(100)).code(),
        Some(0),
        "{}",
        setup.stderr()
    );
}

/// R3 review: a reload that changed the ports of a node that gave up stopped it, which took its
/// scheduled revive, and did not start it again, as it was not active: it stayed stopped until
/// someone started it. Now it starts on its new ports.
#[test]
fn sighup_starts_a_node_that_gave_up_when_its_ports_change() {
    let setup = Setup::new(0, "");
    let ports = free_ports(9);
    let port = ports[0];
    let (admin, _, web) = web_table(port);
    setup.write(&format!("{web}{}", node(0, &ports[1..5])));
    // Every run aborts as zebrad does on a metrics port in use: the node gives up at once.
    let (mut child, notify) = setup.run("port-in-use");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let cookie = signed_in(port, &admin);
    let status = || {
        let body = serde_json::json!({ "node": "fake-0" }).to_string();
        let (status, body) = invoke(port, &cookie, "get_status", &body);
        assert_eq!(status, "200", "{body}");
        serde_json::from_str::<serde_json::Value>(&body).unwrap_or_default()
    };
    let until = |done: &dyn Fn(&serde_json::Value) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let doc = status();
            if done(&doc) {
                return doc;
            }
            assert!(Instant::now() < deadline, "{doc}\n{}", setup.stderr());
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    let gave_up =
        |doc: &serde_json::Value| doc["phase"]["phase"] == "failed" && !doc["revive_at"].is_null();
    let run = until(&gave_up)["run"].as_u64().expect("a run");

    setup.write(&format!("{web}{}", node(0, &ports[5..])));
    sighup(&child);
    until(&|doc| doc["run"].as_u64().is_some_and(|now| now > run) && gave_up(doc));
    sigterm(&child);
    assert_eq!(
        wait(&mut child, Duration::from_secs(100)).code(),
        Some(0),
        "{}",
        setup.stderr()
    );
}

/// A node's stop grace, as the website may raise it in launcher.json, and the website's drain
/// lengthen the stop that `check`'s TimeoutStopSec must cover.
#[test]
fn check_covers_the_longest_stop_grace_and_the_website_drain() {
    let setup = Setup::new(1, "");
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    sigterm(&child);
    assert_eq!(wait(&mut child, Duration::from_secs(100)).code(), Some(0));
    let file = setup.dir.path().join("data/launcher.json");
    let mut saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&file).expect("saved")).expect("json");
    saved["nodes"][0]["stop_grace_secs"] = 300.into();
    fs::write(&file, saved.to_string()).expect("launcher.json can be written");
    let stop = |setup: &Setup| {
        let plan = setup.check();
        let stdout = String::from_utf8_lossy(&plan.stdout).into_owned();
        assert!(plan.status.success(), "{plan:?}");
        let line = stdout
            .lines()
            .find_map(|l| l.strip_prefix("TimeoutStopSec="));
        let secs = line.and_then(|l| l.split_whitespace().next()?.parse::<u64>().ok());
        secs.unwrap_or_else(|| panic!("no TimeoutStopSec:\n{stdout}"))
    };
    // The website's writes drain first, up to 10 s; then 300 s of grace and the 10 s past it,
    // the history's flush and the outbox's drain, and a margin.
    assert_eq!(stop(&setup), 350);
    // Without the website, no drain.
    let config = fs::read_to_string(&setup.config).expect("the config");
    let off = format!("{config}\n[web]\nlisten = \"\"\n");
    fs::write(&setup.config, off).expect("the config can be written");
    assert_eq!(stop(&setup), 340);
}

/// A node follow mode made that a reload's file names becomes the file's at once, in the running
/// registry, which saves it to launcher.json: follow mode no longer touches it, even when its
/// program and ports stay as they were.
#[test]
fn sighup_hands_a_followed_node_to_the_file() {
    let setup = Setup::new(1, "");
    let names_fake0 = fs::read_to_string(&setup.config).expect("the config");
    // A first run saves fake-0; launcher.json then has it as follow mode's, and the file names no
    // node, so the next start keeps it as it is.
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    sigterm(&child);
    assert_eq!(wait(&mut child, Duration::from_secs(100)).code(), Some(0));
    let file = setup.dir.path().join("data/launcher.json");
    let mut saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&file).expect("saved")).expect("json");
    let fake0 = &mut saved["nodes"][0];
    assert_eq!(fake0["id"], "fake-0");
    fake0["followed"] = true.into();
    fake0.as_object_mut().expect("a node").remove("from_file");
    fs::write(&file, saved.to_string()).expect("launcher.json can be written");
    setup.write("");
    fs::remove_file(setup.dir.path().join("notify.sock")).expect("the old socket");
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let saved = setup.saved_nodes();
    assert!(
        saved[0]["followed"] == true && saved[0]["from_file"].is_null(),
        "{saved:?}"
    );

    // The same program and ports: only the owner changes.
    fs::write(&setup.config, names_fake0).expect("the config can be written");
    sighup(&child);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let node = setup.saved_nodes()[0].clone();
        if node["from_file"] == true && node["followed"].is_null() {
            break;
        }
        assert!(Instant::now() < deadline, "{node}\n{}", setup.stderr());
        std::thread::sleep(Duration::from_millis(200));
    }
    sigterm(&child);
    assert_eq!(
        wait(&mut child, Duration::from_secs(100)).code(),
        Some(0),
        "{}",
        setup.stderr()
    );
}

/// With no [alerts] in the file, a start sends to launcher.json's webhook, and so does
/// notify-test.
#[test]
fn notify_test_takes_the_webhook_launcher_json_holds() {
    let (url, got) = sink();
    let mut setup = Setup::new(0, "");
    setup.webhook = String::new();
    // A start saves the file's URL in launcher.json; then the file names none.
    setup.write(&format!("[alerts]\nwebhook_url = \"{url}/hook\"\n"));
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    sigterm(&child);
    assert_eq!(wait(&mut child, Duration::from_secs(60)).code(), Some(0));
    setup.write("");
    let output = setup.command("notify-test").output();
    let output = output.expect("notify-test runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(stdout, "webhook   200\nheartbeat not set\n");
    let post = got.recv_timeout(Duration::from_secs(60)).expect("a POST");
    assert_eq!(post.0, "POST");
}

#[test]
fn notify_test_reaches_a_local_sink() {
    let (url, got) = sink();
    let setup = Setup::new(0, "");
    let output = (setup.command("notify-test"))
        .env("ZEAL_WEBHOOK_URL", format!("{url}/hook"))
        .env("ZEAL_HEARTBEAT_URL", format!("{url}/beat"))
        .output()
        .expect("notify-test runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(stdout, "webhook   200\nheartbeat 200\n");
    let minute = Duration::from_secs(60);
    let post = got.recv_timeout(minute).expect("a POST");
    let get = got.recv_timeout(minute).expect("a GET");
    let body: serde_json::Value = serde_json::from_str(&post.1).expect("json");
    assert_eq!(post.0, "POST");
    assert!(
        body["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("[bench] TEST")),
        "{body}"
    );
    assert_eq!(get.0, "GET");
}

/// `GET /` on the website at `port`: its status and its `Content-Security-Policy`.
fn website(port: u16) -> (String, String) {
    let [status, head, _] = exchange(port, "GET", "/", "", "");
    let csp = head
        .lines()
        .find_map(|line| line.strip_prefix("content-security-policy: "));
    (status, csp.unwrap_or_default().to_string())
}

#[test]
fn the_website_listens_once_an_admin_token_is_set_and_a_taken_port_only_warns() {
    let setup = Setup::new(0, "");
    let [port] = free_ports(1)[..] else {
        unreachable!("one port")
    };
    let admin = token_hash("zeal_a_x");
    let web = |port: u16, token: &str| {
        let rest = format!("[web]\nlisten = \"127.0.0.1:{port}\"\nadmin_token = \"{token}\"\n");
        setup.write(&rest);
        let _ = fs::remove_file(setup.dir.path().join("notify.sock"));
        let (child, notify) = setup.run("ok");
        assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
        child
    };
    let stop = |mut child: Running| {
        sigterm(&child);
        let status = wait(&mut child, Duration::from_secs(60));
        assert_eq!(status.code(), Some(0), "{}", setup.stderr());
    };

    // Without an admin token, nothing listens.
    let child = web(port, "");
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    stop(child);

    // With one, the website serves the UI.
    let child = web(port, &admin);
    let (status, csp) = website(port);
    assert_eq!(status, "200", "{}", setup.stderr());
    assert!(
        csp.starts_with("default-src 'none'; script-src 'self'"),
        "{csp}"
    );
    stop(child);

    // On a port another program holds: a warning, and Zeal runs without the website.
    let taken = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = taken.local_addr().expect("bound").port();
    let child = web(port, &admin);
    let doc = setup.status_until(|doc| doc["nodes"].is_array());
    assert_eq!(doc["nodes"], serde_json::json!([]));
    let warning = format!("addr=127.0.0.1:{port}");
    let logged = setup.stderr();
    assert!(
        logged.contains("the website could not listen: Zeal runs without it"),
        "{logged}"
    );
    assert!(
        logged.contains(&warning) && logged.contains(" WARN "),
        "{logged}"
    );
    stop(child);
}

#[test]
fn the_website_stops_taking_connections_at_sigterm_before_the_nodes_stop() {
    let setup = Setup::new(0, "");
    let ports = free_ports(5);
    let (port, admin) = (ports[0], token_hash("zeal_a_x"));
    let web = format!("[web]\nlisten = \"127.0.0.1:{port}\"\nadmin_token = \"{admin}\"\n");
    setup.write(&(web + &node(0, &ports[1..])));
    // The fake holds on for 5 s once told to stop, as a zebrad shutting down does.
    let (mut child, notify) = setup.run_with("ok", &[("FAKE_ZEBRAD_STOP_DELAY_MS", "5000")]);
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    setup.status_until(|doc| doc["nodes"][0]["state"] == "running");
    assert_eq!(website(port).0, "200", "{}", setup.stderr());
    sigterm(&child);
    while next(&notify) != "STOPPING=1" {}
    let deadline = Instant::now() + Duration::from_secs(60);
    while TcpStream::connect(("127.0.0.1", port)).is_ok() {
        assert!(Instant::now() < deadline, "{}", setup.stderr());
        std::thread::sleep(Duration::from_millis(20));
    }
    // Refused while Zeal still waits for its node, not only once it has exited.
    let running = child.0.try_wait().expect("the child can be waited for");
    let logged = setup.stderr();
    assert!(running.is_none(), "{logged}");
    assert!(!logged.contains("the nodes have stopped"), "{logged}");
    let status = wait(&mut child, Duration::from_secs(60));
    assert_eq!(status.code(), Some(0), "{}", setup.stderr());
    assert!(setup.stderr().contains("the nodes have stopped"));
}

/// A SIGHUP publishes the file's tokens before the rest of the file is refused: a node whose
/// network changed, or a new data_dir that waits for a restart. What a refused file names is not
/// the file's on the website.
#[test]
fn sighup_rotates_the_tokens_even_when_the_rest_of_the_file_is_refused() {
    let setup = Setup::new(0, "");
    let ports = free_ports(5);
    let (port, fake) = (ports[0], node(0, &ports[1..]));
    let [old, mid, new] = ["o", "m", "n"].map(|c| format!("zeal_a_{}", c.repeat(43)));
    let web = |token: &str| {
        let hash = token_hash(token);
        format!("[web]\nlisten = \"127.0.0.1:{port}\"\nadmin_token = \"{hash}\"\n")
    };
    setup.write(&(web(&old) + &fake));
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let session = |cookie: &str| {
        let [status, ..] = exchange(port, "GET", "/api/v1/session", cookie, "");
        status
    };
    let (status, first) = sign_in(port, &old);
    assert_eq!(status, "204", "{}", setup.stderr());
    assert!(first.starts_with(&format!("zeal-{port}=")), "{first}");
    assert_eq!(session(&first), "200");

    // Each file is refused after its token replaced the one before: the session signed in with
    // that one ends, and only the new token signs in.
    let status_addr = format!("status_addr = \"127.0.0.1:{}\"", setup.port);
    let file = |dir: &str, rest: String| {
        let dir = setup.dir.path().join(dir);
        format!("data_dir = {dir:?}\nname = \"bench\"\n{status_addr}\n{rest}")
    };
    let rotate = |text: String, refused: &str, [was, cookie]: [&str; 2], token: &str| {
        fs::write(&setup.config, text).expect("the config can be written");
        sighup(&child);
        let deadline = Instant::now() + Duration::from_secs(30);
        while !setup.stderr().contains(refused) {
            assert!(Instant::now() < deadline, "{}", setup.stderr());
            std::thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(session(cookie), "401");
        assert_eq!(sign_in(port, was).0, "401");
        let (status, fresh) = sign_in(port, token);
        assert_eq!((status.as_str(), session(&fresh).as_str()), ("204", "200"));
        fresh
    };
    let perf = "[perf]\nenabled = false\n";
    let mainnet = file(
        "data",
        web(&mid) + perf + &fake.replace("testnet", "mainnet"),
    );
    let refused = "node fake-0: launcher.json has it with another kind, network or prune";
    let second = rotate(mainnet, refused, [&old, &first], &mid);
    let (_, settings) = invoke(port, &second, "get_settings", "{}");
    let mut settings: serde_json::Value = serde_json::from_str(&settings).expect("json");
    let enabled = settings["perf"]["enabled"].as_bool().expect("a bool");
    settings["perf"]["enabled"] = (!enabled).into();
    let body = serde_json::json!({ "settings": settings }).to_string();
    assert_eq!(invoke(port, &second, "set_settings", &body).0, "200");
    let moved = setup.dir.path().join("moved");
    let waits = format!("a new data_dir, {}, waits for a restart", moved.display());
    let elsewhere = file("moved", web(&new) + &fake);
    let third = rotate(elsewhere, &waits, [&mid, &second], &new);
    let logged = setup.stderr();
    let reloads = logged.matches("web: tokens reloaded").count();
    assert_eq!(reloads, 2, "{logged}");
    assert!(logged.contains("web: s1 admin signed in"), "{logged}");
    let cookies = [&first, &second, &third].map(|c| c.split('=').nth(1).unwrap_or("none"));
    for secret in [&old[7..], &mid[7..], &new[7..]].into_iter().chain(cookies) {
        assert!(!logged.contains(secret), "{secret}");
    }
    sigterm(&child);
    assert_eq!(
        wait(&mut child, Duration::from_secs(60)).code(),
        Some(0),
        "{}",
        setup.stderr()
    );
}

/// `method path` on the website at `port` from its loopback page, as JSON with `cookie`: the
/// status, the head and the body.
fn exchange(port: u16, method: &str, path: &str, cookie: &str, body: &str) -> [String; 3] {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the website listens");
    let len = body.len();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost:{port}\r\nOrigin: http://localhost:{port}\r\n\
         Content-Type: application/json\r\nCookie: {cookie}\r\nContent-Length: {len}\r\n\
         Connection: close\r\n\r\n{body}"
    );
    stream
        .write_all(request.as_bytes())
        .expect("the request is sent");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("an answer");
    let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
    let status = head.split(' ').nth(1).unwrap_or_default();
    [status, head, body].map(str::to_string)
}

/// A sign-in at `port` with `token`: its status, and the `name=id` of the cookie it sets.
fn sign_in(port: u16, token: &str) -> (String, String) {
    let body = format!("{{\"token\":\"{token}\"}}");
    let [status, head, _] = exchange(port, "POST", "/api/v1/login", "", &body);
    let set = head
        .lines()
        .find_map(|line| line.strip_prefix("set-cookie: "));
    let cookie = set
        .and_then(|set| set.split(';').next())
        .unwrap_or_default();
    (status, cookie.to_string())
}

/// The `name=id` of a session `token` signs in to at `port`.
fn signed_in(port: u16, token: &str) -> String {
    let (status, cookie) = sign_in(port, token);
    assert!(status == "204" && !cookie.is_empty(), "{status}");
    cookie
}

/// The status and the body of the command `name` with `body`, run by `cookie`'s session.
fn invoke(port: u16, cookie: &str, name: &str, body: &str) -> (String, String) {
    let [status, _, body] = exchange(
        port,
        "POST",
        &format!("/api/v1/invoke/{name}"),
        cookie,
        body,
    );
    (status, body)
}

/// Every file under `dir`, as bytes, with its path.
fn files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files(&path));
        } else if let Ok(bytes) = fs::read(&path) {
            found.push((path, bytes));
        }
    }
    found
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

/// The website's tokens, and the `[web]` table that holds their hashes for a listener at `port`.
fn web_table(port: u16) -> (String, String, String) {
    let (admin, viewer) = (
        format!("zeal_a_{}", "A".repeat(43)),
        format!("zeal_v_{}", "V".repeat(43)),
    );
    let table = format!(
        "[web]\nlisten = \"127.0.0.1:{port}\"\nadmin_token = \"{}\"\nviewer_token = \"{}\"\n",
        token_hash(&admin),
        token_hash(&viewer)
    );
    (admin, viewer, table)
}

/// What the website never serves, logs or saves.
const SECRET: &str = "SENTINEL-5e7a";
/// A peer's address, which the website serves but Zeal never logs or saves.
const PEER_IP: &str = "198.51.100.77";

#[test]
fn the_website_reads_logs_and_polls_and_never_logs_saves_or_serves_a_secret() {
    let mut setup = Setup::new(0, "");
    let ports = free_ports(5);
    let port = ports[0];
    let (admin, viewer, web) = web_table(port);
    let peers = setup.dir.path().join("peers.json");
    let peer = serde_json::json!({"addr": format!("{PEER_IP}:18233"), "inbound": false,
        "connection_state": "connected", "subver": "/Zebra:7.3.0/", "version": 170_140});
    fs::write(&peers, serde_json::json!({ "peers": [peer] }).to_string()).expect("peers");
    let urls = format!(
        "[alerts]\nwebhook_url = \"http://127.0.0.1:9/{SECRET}-file-hook\"\n\
         heartbeat_url = \"http://127.0.0.1:9/{SECRET}-file-beat\"\n"
    );
    setup.write(&format!("{web}{urls}{}", node(0, &ports[1..])));
    setup.webhook = format!("http://127.0.0.1:9/{SECRET}-env-hook");
    let beat = format!("http://127.0.0.1:9/{SECRET}-env-beat");
    let peers = peers.display().to_string();
    let env = [
        ("ZEAL_LOG", "trace"),
        ("ZEAL_HEARTBEAT_URL", &beat),
        ("FAKE_ZEBRAD_PEERS", &peers),
    ];
    let (mut child, notify) = setup.run_with("stderr-flood", &env);
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    setup.status_until(|doc| doc["nodes"][0]["state"] == "running");
    let (a, v) = (signed_in(port, &admin), signed_in(port, &viewer));
    let call = |cookie: &str, name: &str, body: &str| {
        let (status, body) = invoke(port, cookie, name, body);
        let value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
        (status, body, value)
    };
    let node = r#""node":"fake-0""#;

    // The peers, with their IPs, once PeerWatch has asked.
    let deadline = Instant::now() + Duration::from_secs(90);
    while !call(&v, "get_node_peers", &format!("{{{node}}}"))
        .1
        .contains(PEER_IP)
    {
        assert!(Instant::now() < deadline, "{}", setup.stderr());
        std::thread::sleep(Duration::from_millis(500));
    }

    // The log, from `since` on, in answers of at most 256 KiB: a gap marker for the lines the
    // ring of 2,000 lost, then each line once.
    let deadline = Instant::now() + Duration::from_secs(60);
    let (mut since, mut seqs, mut flood) = (1, Vec::new(), false);
    loop {
        let (status, body, lines) =
            call(&v, "log_history", &format!("{{{node},\"since\":{since}}}"));
        assert_eq!(status, "200", "{body}");
        assert!(body.len() <= 256 * 1024, "{}", body.len());
        let lines = lines.as_array().cloned().unwrap_or_default();
        if seqs.is_empty() {
            let dropped = lines[0]["dropped"].as_u64().expect("a gap marker first");
            assert!(dropped > 2_000, "{dropped}");
        }
        flood |= lines
            .iter()
            .any(|line| line["message"] == "flood line 19999");
        seqs.extend(
            lines
                .iter()
                .filter(|line| line["dropped"].is_null())
                .map(|line| line["seq"].as_u64().expect("a seq")),
        );
        match lines.last() {
            Some(last) => since = last["seq"].as_u64().expect("a seq") + 1,
            None if flood => break,
            None => assert!(Instant::now() < deadline, "{}", setup.stderr()),
        }
    }
    assert!(
        seqs.windows(2).all(|pair| pair[1] == pair[0] + 1),
        "{seqs:?}"
    );
    let ring = call(
        &v,
        "log_history",
        &format!("{{{node},\"since\":1000000000}}"),
    )
    .2;
    let ring = ring.as_array().cloned().unwrap_or_default();
    assert!(ring.len() > 1 && ring[0]["dropped"].is_null(), "{ring:?}");

    // A poll gives the snapshots; a node added between two polls is in the next one's list
    // and tick.
    let (status, _, poll) = call(&v, "web_poll", "{}");
    assert_eq!(status, "200");
    assert_eq!(poll["nodes"], call(&v, "list_nodes", "{}").2);
    assert_eq!(poll["statuses"][0]["node"], "fake-0");
    // The file names fake-0 and sets `status_addr` and `[alerts]`, nothing else: the page shows
    // those read-only.
    assert_eq!(
        poll["owns"],
        serde_json::json!({
            "nodes": ["fake-0"], "status_addr": true, "alerts": true, "perf": false,
            "crawl": false, "geoip": false,
        })
    );
    assert_eq!(
        poll["statuses"][0]["value"]["phase"],
        call(&v, "get_status", &format!("{{{node}}}")).2["phase"]
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970");
    let server = poll["server_now_ms"].as_u64().expect("the server's clock");
    assert!(server.abs_diff(u64::try_from(now.as_millis()).expect("ms fit")) < 60_000);
    let fake = fake_zebrad().display().to_string();
    let draft = |program: &str| {
        format!(
            r#"{{"draft":{{"kind":"zebrad","network":"testnet","name":"web","program":{program},"autostart":false}}}}"#
        )
    };
    let launcher_json = setup.dir.path().join("data").join("launcher.json");
    let before = fs::read(&launcher_json).expect("launcher.json");
    for (name, body) in [
        ("add_node", draft(r#"{"from":"bundled"}"#)),
        (
            "update_node",
            format!(r#"{{{node},"update":{{"program":{{"from":"bundled_nightly"}}}}}}"#),
        ),
    ] {
        let (status, said, _) = call(&a, name, &body);
        assert_eq!(
            (status.as_str(), said),
            ("422", format!("{BUNDLED_REFUSED:?}")),
            "{name}"
        );
    }
    assert_eq!(fs::read(&launcher_json).expect("launcher.json"), before);
    let missing = format!(r#"{{"from":"file","path":"/nonexistent/{SECRET}/zebrad"}}"#);
    assert_eq!(call(&a, "add_node", &draft(&missing)).0, "422");
    let (status, body, added) = call(
        &a,
        "add_node",
        &draft(&format!(r#"{{"from":"file","path":{fake:?}}}"#)),
    );
    assert_eq!(status, "200", "{body}");
    let poll = call(&v, "web_poll", "{}").2;
    let listed = |list: &serde_json::Value, key: &str| {
        (list.as_array().into_iter().flatten()).any(|n| n[key] == added["id"])
    };
    assert!(
        listed(&poll["nodes"], "id") && listed(&poll["tick"]["nodes"], "id"),
        "{poll}"
    );

    // Each read answers a viewer, and nothing served holds a secret.
    let admin_hash = token_hash(&admin);
    let mut served = vec![exchange(port, "GET", "/api/v1/session", &v, "").join("\n")];
    for (name, body) in [
        ("list_nodes", "{}".to_string()),
        ("get_status", format!("{{{node}}}")),
        ("log_history", format!("{{{node},\"since\":0}}")),
        ("read_config", format!("{{{node}}}")),
        ("get_settings", "{}".into()),
        ("get_node_peers", format!("{{{node}}}")),
        (
            "get_peers",
            r#"{"query":{"network":"testnet","set":"connected","map":true}}"#.into(),
        ),
        ("get_origins", r#"{"network":"testnet","since":0}"#.into()),
        (
            "get_series",
            r#"{"nodes":["fake-0","fake-0","zeal"],"kind":"cpu_cores","span":"h1","since":null}"#
                .into(),
        ),
        ("compare_nodes", r#"{"nodes":["fake-0"]}"#.into()),
        (
            "get_peer_history",
            r#"{"network":"testnet","rangeSecs":3600}"#.into(),
        ),
        ("get_herd", "{}".into()),
        ("get_status_doc", r#"{"alerts":true}"#.into()),
        ("get_perf_view", r#"{"network":"testnet"}"#.into()),
        ("list_releases", r#"{"kind":"zebrad","tag":null}"#.into()),
        ("node_ids_with_files", "{}".into()),
        ("web_poll", "{}".into()),
    ] {
        let (status, body, value) = call(&v, name, &body);
        assert_eq!(status, "200", "{name}: {body}");
        if name == "get_series" {
            let named = |id: &str| {
                value["series"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|s| s["node"] == id)
                    .count()
            };
            assert!(named("fake-0") <= 1 && named("zeal") <= 1, "{value}");
        }
        served.push(body);
    }

    // Eleven names are one more than 8 nodes, `zeal` and `machine`.
    let eleven: Vec<String> = (0..11).map(|n| format!("n{n}")).collect();
    let nodes = serde_json::json!(eleven);
    let series = format!(r#"{{"nodes":{nodes},"kind":"cpu_cores","span":"h1"}}"#);
    assert_eq!(call(&v, "get_series", &series).0, "400");
    let compared = format!(r#"{{"nodes":{nodes}}}"#);
    assert_eq!(call(&v, "compare_nodes", &compared).0, "400");

    // A save from the web keeps the alert URLs, whatever it sends.
    let urls_saved = || {
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&launcher_json).expect("launcher.json"))
                .expect("json");
        [
            saved["alerts"]["webhook_url"].clone(),
            saved["alerts"]["heartbeat_url"].clone(),
        ]
    };
    let kept = urls_saved();
    let mut settings = call(&v, "get_settings", "{}").2;
    let (status, body, _) = call(
        &a,
        "set_settings",
        &serde_json::json!({ "settings": settings }).to_string(),
    );
    assert_eq!(status, "200", "{body}");
    served.push(body);
    assert_eq!(urls_saved(), kept);
    settings["alerts"]["webhook_url"] = format!("http://127.0.0.1:9/{SECRET}-set").into();
    let (status, body, _) = call(
        &a,
        "set_settings",
        &serde_json::json!({ "settings": settings }).to_string(),
    );
    assert_eq!(status, "200", "{body}");
    assert_eq!(urls_saved(), kept);

    // A config saved from the web, on the node stopped (a restart could find its port taken by
    // another test's client), and refusals whose path, query and body hold a secret.
    let (status, body, _) = call(&a, "stop_node", &format!("{{{node}}}"));
    assert_eq!(status, "200", "{body}");
    let doc = call(&a, "read_config", &format!("{{{node}}}")).2;
    // A Zakura node key's line, which the file keeps and a viewer never reads.
    let text = format!(
        "{}\n# zakura_node_secret_key = \"{SECRET}-apply\"\n",
        doc["text"].as_str().expect("the text")
    );
    let apply = serde_json::json!({"node": "fake-0", "text": text, "token": doc["token"]});
    let (status, body, _) = call(&a, "apply_config", &apply.to_string());
    assert_eq!(status, "200", "{body}");
    let (status, body, read) = call(&v, "read_config", &format!("{{{node}}}"));
    assert_eq!(status, "200", "{body}");
    let redacted = "# zakura_node_secret_key = \"[redacted]\"";
    assert!(
        read["text"]
            .as_str()
            .is_some_and(|text| text.contains(redacted)),
        "{body}"
    );
    assert_eq!(
        read["token"], "",
        "a viewer has no token to apply the text with"
    );
    served.push(body);
    let path = format!("/api/v1/invoke/{SECRET}?q={SECRET}");
    for (status, cookie, path, body) in [
        ("401", "", path.as_str(), SECRET.to_string()),
        ("403", v.as_str(), "/api/v1/invoke/stop_node", SECRET.into()),
        ("404", a.as_str(), &path, SECRET.into()),
        (
            "413",
            a.as_str(),
            "/api/v1/invoke/stop_node",
            SECRET.repeat(2000),
        ),
    ] {
        let answer = exchange(port, "POST", path, cookie, &body);
        assert_eq!(answer[0], status, "{answer:?}");
        served.push(answer.join("\n"));
    }
    for body in &served {
        for secret in [SECRET, &admin_hash[7..], &admin[7..], &viewer[7..]] {
            assert!(!body.contains(secret), "{secret} served: {body}");
        }
    }

    sigterm(&child);
    assert_eq!(
        wait(&mut child, Duration::from_secs(60)).code(),
        Some(0),
        "{}",
        setup.stderr()
    );
    let logged = setup.stderr();
    assert!(logged.contains(" TRACE "), "captured at TRACE");
    assert!(
        logged.contains("web: s1 admin apply_config node=fake-0"),
        "{logged}"
    );
    let ids = [&a, &v].map(|cookie| cookie.split('=').nth(1).unwrap_or("none").to_string());
    // The nodes' logs; launcher.json, which holds the file's alert URLs; and the whole folder.
    let data = setup.dir.path().join("data");
    let all = files(&data);
    let logs: Vec<_> = (all.iter())
        .filter(|(path, _)| path.extension().is_some_and(|ext| ext == "log"))
        .collect();
    assert!(
        logs.iter().any(|(path, _)| path.ends_with("zebrad.log")),
        "{all:?}"
    );
    for secret in [SECRET, &admin[7..], &viewer[7..], &ids[0], &ids[1], PEER_IP] {
        assert!(!logged.contains(secret), "{secret} logged");
        for (path, bytes) in &logs {
            assert!(!contains(bytes, secret), "{secret} in {}", path.display());
        }
    }
    let saved = fs::read(&launcher_json).expect("launcher.json");
    for secret in [
        &format!("{SECRET}-set"),
        &format!("{SECRET}/"),
        &admin[7..],
        &ids[0],
    ] {
        assert!(!contains(&saved, secret), "{secret} in launcher.json");
    }
    for (path, bytes) in &all {
        assert!(
            !contains(bytes, PEER_IP),
            "the peer's IP in {}",
            path.display()
        );
    }
}

#[test]
fn the_websites_config_writes_run_as_the_desktops_and_outlive_their_client() {
    let setup = Setup::new(0, "");
    let ports = free_ports(5);
    let port = ports[0];
    let (admin, _, web) = web_table(port);
    setup.write(&format!("{web}{}", node(0, &ports[1..])));
    // A stop takes 3 s, so the first save still runs when the second comes.
    let (mut child, notify) = setup.run_with("ok", &[("FAKE_ZEBRAD_STOP_DELAY_MS", "3000")]);
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    setup.status_until(|doc| doc["nodes"][0]["state"] == "running");
    let pid = setup.pid("fake-0").expect("fake-0 runs");
    let (one, two) = (signed_in(port, &admin), signed_in(port, &admin));
    let node = r#"{"node":"fake-0"}"#;
    let doc: serde_json::Value =
        serde_json::from_str(&invoke(port, &one, "read_config", node).1).expect("json");
    let text = doc["text"].as_str().expect("the text").to_string();
    let apply = |text: &str| {
        serde_json::json!({"node": "fake-0", "text": text, "token": doc["token"]}).to_string()
    };

    // The first session's save, whose client goes at once.
    let body = apply(&format!("{text}\n# one\n"));
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the website listens");
    write!(
        stream,
        "POST /api/v1/invoke/apply_config HTTP/1.1\r\nHost: localhost:{port}\r\n\
         Origin: http://localhost:{port}\r\nContent-Type: application/json\r\nCookie: {one}\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .expect("the request is sent");
    // The save holds the apply slot from before its stop until zebrad's RPC answers after the
    // start: once the node is no longer running, the slot is taken.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let doc: serde_json::Value =
            serde_json::from_str(&invoke(port, &one, "get_status", node).1).unwrap_or_default();
        if doc["phase"]["phase"]
            .as_str()
            .is_some_and(|phase| phase != "running")
        {
            break;
        }
        assert!(Instant::now() < deadline, "{doc}\n{}", setup.stderr());
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(stream);
    let (status, said) = invoke(
        port,
        &two,
        "apply_config",
        &apply(&format!("{text}\n# two\n")),
    );
    assert_eq!(status, "422", "{said}");
    assert!(said.contains("\"apply_in_progress\""), "{said}");
    // The first completes its stop and its start.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let doc: serde_json::Value =
            serde_json::from_str(&invoke(port, &one, "read_config", node).1).expect("json");
        let restarted = setup.pid("fake-0").is_some_and(|now| now != pid);
        if doc["text"]
            .as_str()
            .is_some_and(|text| text.contains("# one"))
            && restarted
        {
            break;
        }
        assert!(Instant::now() < deadline, "{}", setup.stderr());
        std::thread::sleep(Duration::from_millis(200));
    }
    setup.status_until(|doc| doc["nodes"][0]["state"] == "running");

    // An edit of the managed RPC keys saves the managed values.
    let doc: serde_json::Value =
        serde_json::from_str(&invoke(port, &one, "read_config", node).1).expect("json");
    let text = doc["text"].as_str().expect("the text");
    let mut section = "";
    let edited: Vec<String> = text
        .lines()
        .map(|line| {
            if line.starts_with('[') {
                section = line;
            }
            match (section, line.split('=').next().map(str::trim)) {
                ("[rpc]", Some("listen_addr")) => "listen_addr = \"0.0.0.0:18232\"".into(),
                ("[rpc]", Some("enable_cookie_auth")) => "enable_cookie_auth = false".into(),
                _ => line.to_string(),
            }
        })
        .collect();
    assert_ne!(edited.join("\n"), text.trim_end());
    let body =
        serde_json::json!({"node": "fake-0", "text": edited.join("\n"), "token": doc["token"]});
    // Once the first save has let its gate go: it waits for zebrad's RPC after the start.
    let (deadline, mut tries) = (Instant::now() + Duration::from_secs(60), 0);
    let (status, said) = loop {
        tries += 1;
        let (status, said) = invoke(port, &one, "apply_config", &body.to_string());
        if !said.contains("apply_in_progress") || Instant::now() > deadline {
            break (status, said);
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(status, "200", "{said}");
    let doc: serde_json::Value =
        serde_json::from_str(&invoke(port, &one, "read_config", node).1).expect("json");
    let saved: toml::Table = doc["text"]
        .as_str()
        .expect("the text")
        .parse()
        .expect("toml");
    let rpc = &saved["rpc"];
    assert_eq!(rpc["enable_cookie_auth"].as_bool(), Some(true), "{saved:?}");
    let listen = rpc["listen_addr"].as_str().unwrap_or_default();
    assert!(listen.starts_with("127.0.0.1:"), "{saved:?}");

    // Eight starts at once: each runs, with its audit line.
    let starts: Vec<_> = (0..8)
        .map(|_| {
            let two = two.clone();
            std::thread::spawn(move || invoke(port, &two, "start_node", r#"{"node":"fake-0"}"#).0)
        })
        .collect();
    for start in starts {
        let status = start.join().expect("an answer");
        assert!(status == "200" || status == "422", "{status}");
    }
    sigterm(&child);
    assert_eq!(
        wait(&mut child, Duration::from_secs(60)).code(),
        Some(0),
        "{}",
        setup.stderr()
    );
    let logged = setup.stderr();
    assert_eq!(
        logged
            .matches("web: s2 admin start_node node=fake-0\n")
            .count(),
        8,
        "{logged}"
    );
    // The save whose client went, and each try of the managed edit: a line each.
    let applies = logged.matches("web: s1 admin apply_config node=fake-0\n");
    assert_eq!(applies.count(), 1 + tries, "{logged}");
    let refused = logged.matches("web: s2 admin apply_config node=fake-0\n");
    assert_eq!(refused.count(), 1, "{logged}");
}

/// What `headless.toml` names is the file's: the website cannot remove or move its nodes, or
/// those follow mode runs, or change a setting it sets. A node or a setting the website made
/// outlives a reload and a restart, which still apply the file's; a node follow mode made but no
/// longer runs is the website's.
#[test]
fn the_website_leaves_what_headless_toml_names_to_the_file() {
    let setup = Setup::new(0, "");
    let ports = free_ports(9);
    let port = ports[0];
    let (admin, _, web) = web_table(port);
    setup.write(&format!(
        "{web}[map]\ncrawl = false\n{}",
        node(0, &ports[1..5])
    ));
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let call = |cookie: &str, name: &str, body: serde_json::Value| {
        invoke(port, cookie, name, &body.to_string())
    };
    let refused = |why: &str| ("422".to_string(), format!("{why:?}"));
    let declared = refused("declared in headless.toml: edit the file and reload");
    let a = signed_in(port, &admin);

    // The file's node is neither removed nor moved, but renamed.
    let roles = ["p2p", "rpc", "metrics", "health"];
    let moved: Vec<_> = (roles.iter().zip(&ports[5..]))
        .map(|(role, port)| serde_json::json!({"role": role, "port": port}))
        .collect();
    let fake0 = |update: serde_json::Value| serde_json::json!({"node": "fake-0", "update": update});
    // Stopped, so only its owner refuses the move of its data folder.
    let (status, body) = call(&a, "stop_node", serde_json::json!({"node": "fake-0"}));
    assert_eq!(status, "200", "{body}");
    let elsewhere = setup.dir.path().join("elsewhere");
    fs::create_dir(&elsewhere).expect("the folder can be made");
    for (name, body) in [
        (
            "remove_node",
            serde_json::json!({"node": "fake-0", "deleteData": false}),
        ),
        (
            "choose_data_dir",
            serde_json::json!({"node": "fake-0", "path": elsewhere}),
        ),
        ("update_node", fake0(serde_json::json!({ "ports": moved }))),
        (
            "update_node",
            fake0(serde_json::json!({"network": "mainnet"})),
        ),
        (
            "update_node",
            fake0(serde_json::json!({"autostart": false})),
        ),
    ] {
        assert_eq!(call(&a, name, body), declared, "{name}");
    }
    let (status, body) = call(
        &a,
        "update_node",
        fake0(serde_json::json!({"name": "renamed"})),
    );
    assert_eq!(status, "200", "{body}");

    // Two nodes the website adds are the website's.
    let fake = fake_zebrad().display().to_string();
    let added: Vec<String> = ["web-a", "web-b"]
        .iter()
        .map(|name| {
            let program = serde_json::json!({"from": "file", "path": fake});
            let draft = serde_json::json!({"kind": "zebrad", "network": "testnet", "name": name,
                "program": program, "autostart": false});
            let (status, body) = call(&a, "add_node", serde_json::json!({ "draft": draft }));
            assert_eq!(status, "200", "{body}");
            let node: serde_json::Value = serde_json::from_str(&body).expect("json");
            node["id"].as_str().expect("an id").to_string()
        })
        .collect();

    // The crawler and the status address are the file's; perf, which it leaves out, the website's.
    let (_, body) = call(&a, "get_settings", serde_json::json!({}));
    let settings: serde_json::Value = serde_json::from_str(&body).expect("json");
    let set = |key: &str, value: serde_json::Value| {
        let mut settings = settings.clone();
        settings[key] = value;
        call(
            &a,
            "set_settings",
            serde_json::json!({ "settings": settings }),
        )
    };
    assert_eq!(set("crawl_network", true.into()), declared);
    let listen = format!("127.0.0.1:{port}");
    assert_eq!(set("status_addr", listen.into()), declared);
    let (status, body) = set("perf", serde_json::json!({"enabled": false}));
    assert_eq!(status, "200", "{body}");

    // A reload moves fake-0 and drops `[map] crawl`; the website's nodes and perf stay.
    setup.write(&format!("{web}{}", node(0, &ports[5..])));
    sighup(&child);
    let saved_ports = |node: &serde_json::Value| -> Vec<u64> {
        let ports = node["ports"].as_array().into_iter().flatten();
        ports.filter_map(|port| port["port"].as_u64()).collect()
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let saved = setup.saved_nodes();
        let fake0 = saved.iter().find(|node| node["id"] == "fake-0");
        if fake0.is_some_and(|node| saved_ports(node).contains(&u64::from(ports[5]))) {
            break;
        }
        assert!(Instant::now() < deadline, "{saved:?}\n{}", setup.stderr());
        std::thread::sleep(Duration::from_millis(200));
    }
    let launcher_json = setup.dir.path().join("data/launcher.json");
    let saved = || -> serde_json::Value {
        let text = fs::read_to_string(&launcher_json).expect("launcher.json");
        serde_json::from_str(&text).expect("json")
    };
    let ids = |saved: serde_json::Value| -> Vec<String> {
        let nodes = saved["nodes"].as_array().cloned().unwrap_or_default();
        (nodes.iter())
            .filter_map(|node| node["id"].as_str().map(str::to_string))
            .collect()
    };
    assert_eq!(ids(saved()), ["fake-0", &added[0], &added[1]]);
    assert_eq!(saved()["perf"]["enabled"], false);
    sigterm(&child);
    assert_eq!(
        wait(&mut child, Duration::from_secs(100)).code(),
        Some(0),
        "{}",
        setup.stderr()
    );

    // A restart keeps them too, with web-b made follow mode's as its window would make it. With
    // no `[releases] follow` in the file, follow mode never touches web-b: it is the website's.
    let mut edited = saved();
    for node in edited["nodes"].as_array_mut().into_iter().flatten() {
        if node["id"] == added[1].as_str() {
            node["followed"] = true.into();
        }
    }
    fs::write(&launcher_json, edited.to_string()).expect("launcher.json can be written");
    fs::remove_file(setup.dir.path().join("notify.sock")).expect("the old socket");
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    assert_eq!(ids(saved()), ["fake-0", &added[0], &added[1]]);
    assert_eq!(saved()["perf"]["enabled"], false);
    let a = signed_in(port, &admin);
    let remove = |id: &str| {
        call(
            &a,
            "remove_node",
            serde_json::json!({"node": id, "deleteData": false}),
        )
    };
    for id in &added {
        let (status, body) = remove(id);
        assert_eq!(status, "200", "{id}: {body}");
    }
    sigterm(&child);
    assert_eq!(
        wait(&mut child, Duration::from_secs(100)).code(),
        Some(0),
        "{}",
        setup.stderr()
    );
}

/// A setting the reloaded file sets is the file's once the reload applied it, though the reload
/// still waits on a dropped node's stop: the website cannot overwrite it meanwhile.
#[test]
fn a_reloads_settings_are_the_files_while_it_still_stops_a_node() {
    let setup = Setup::new(0, "");
    let ports = free_ports(5);
    let port = ports[0];
    let (admin, _, web) = web_table(port);
    setup.write(&format!("{web}{}", node(0, &ports[1..])));
    let stop = [("FAKE_ZEBRAD_STOP_DELAY_MS", "15000")];
    let (mut child, notify) = setup.run_with("ok", &stop);
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    setup.status_until(|doc| states(doc) == [("fake-0".into(), "running".into())]);
    let a = signed_in(port, &admin);
    let (_, body) = invoke(port, &a, "get_settings", "{}");
    let mut settings: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(settings["perf"]["enabled"], true);

    // The reload turns perf off and drops fake-0, whose stop takes 15 s. Its settings apply,
    // and the website takes them as the file's, before that stop begins.
    setup.write(&format!("{web}[perf]\nenabled = false\n"));
    sighup(&child);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !(setup.stderr()).contains("SIGHUP: the file's settings apply; its nodes follow") {
        assert!(Instant::now() < deadline, "{}", setup.stderr());
        std::thread::sleep(Duration::from_millis(100));
    }
    let (_, body) = invoke(port, &a, "get_settings", "{}");
    let now: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(now["perf"]["enabled"], false, "{body}");
    let ids: Vec<_> = (setup.saved_nodes().iter())
        .filter_map(|node| node["id"].as_str().map(str::to_string))
        .collect();
    assert_eq!(ids, ["fake-0"], "the reload still stops it");
    settings["perf"]["enabled"] = true.into();
    let body = serde_json::json!({ "settings": settings }).to_string();
    let declared = "\"declared in headless.toml: edit the file and reload\"";
    assert_eq!(
        invoke(port, &a, "set_settings", &body),
        ("422".into(), declared.into())
    );
    sigterm(&child);
    assert_eq!(
        wait(&mut child, Duration::from_secs(100)).code(),
        Some(0),
        "{}",
        setup.stderr()
    );
}

/// `[map] geoip` waits for a restart, and so does its Cancel: Zeal keeps the table current as the
/// file it started with says, so a reload that turns geoip on leaves Cancel to the website.
#[test]
fn geoip_cancel_follows_the_file_zeal_started_with() {
    let setup = Setup::new(0, "");
    let port = free_ports(1)[0];
    let (admin, _, web) = web_table(port);
    setup.write(&web);
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let a = signed_in(port, &admin);
    let cancel = || invoke(port, &a, "geoip", r#"{"action":"cancel"}"#);
    assert_eq!(cancel(), ("200".into(), "null".into()));

    // The reload says when it applied; `[perf]` off shows that its keys did.
    setup.write(&format!(
        "{web}[map]\ngeoip = true\n[perf]\nenabled = false\n"
    ));
    sighup(&child);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !setup.stderr().contains("SIGHUP: config applied") {
        assert!(Instant::now() < deadline, "{}", setup.stderr());
        std::thread::sleep(Duration::from_millis(100));
    }
    let (_, body) = invoke(port, &a, "get_settings", "{}");
    let now: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(now["perf"]["enabled"], false, "{body}");
    assert!(setup.stderr().contains("[map] geoip"), "{}", setup.stderr());
    assert_eq!(cancel(), ("200".into(), "null".into()));
    sigterm(&child);
    assert_eq!(
        wait(&mut child, Duration::from_secs(100)).code(),
        Some(0),
        "{}",
        setup.stderr()
    );
}

/// `zeal-headless top --once` with `args` and `env`, at 100 columns, without `$ZEAL_TOKEN`
/// unless `env` sets it.
fn top(args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(BIN)
        .arg("top")
        .arg("--once")
        .args(args)
        .env("COLUMNS", "100")
        .env_remove("ZEAL_TOKEN")
        .env_remove("NO_COLOR")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .expect("top runs")
}

/// [`top`] until its stdout satisfies `done`, within a minute: the status document is built
/// every few seconds, so the nodes' states take a while to show.
fn top_until(args: &[&str], env: &[(&str, &str)], done: impl Fn(&str) -> bool) -> Output {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let output = top(args, env);
        if done(&texts(&output).0) {
            return output;
        }
        assert!(Instant::now() < deadline, "{output:?}");
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Whether `stdout` shows both fake nodes.
fn shows_both(stdout: &str) -> bool {
    stdout.contains("fake-0") && stdout.contains("fake-1")
}

#[test]
fn top_once_reads_the_local_status_document() {
    let setup = Setup::new(2, "");
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let config = setup.config.to_str().expect("a temporary path is text");
    let args = ["--config", config];
    let output = top_until(&args, &[], |out| {
        shows_both(out) && out.contains("2 running")
    });
    let (stdout, stderr) = texts(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stdout.contains("bench · local"), "{stdout}");
    assert!(stdout.contains("  Total"), "{stdout}");
    assert!(stdout.contains("Zeal: "), "{stdout}");
    // Plain text: no colours, no cursor moves, no alternate screen.
    assert!(!output.stdout.contains(&0x1b), "{stdout}");
    assert!(
        stdout.lines().all(|line| line.chars().count() <= 100),
        "{stdout}"
    );

    sigterm(&child);
    let status = wait(&mut child, Duration::from_secs(100));
    assert_eq!(status.code(), Some(0), "{}", setup.stderr());
}

#[test]
fn top_once_reads_a_remote_zeal_through_the_website_with_a_token() {
    let setup = Setup::new(0, "");
    let ports = free_ports(9);
    let port = ports[0];
    let (admin, viewer, web) = web_table(port);
    let nodes: String = (ports[1..].chunks(4).enumerate())
        .map(|(index, ports)| node(index, ports))
        .collect();
    setup.write(&(web + &nodes));
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let url = format!("http://127.0.0.1:{port}/");

    // A viewer reads it, read-only.
    let args = ["--url", url.as_str()];
    let as_viewer = [("ZEAL_TOKEN", viewer.as_str())];
    let output = top_until(&args, &as_viewer, shows_both);
    let (stdout, stderr) = texts(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stdout.contains("viewer (read-only)"), "{stdout}");
    assert!(stdout.contains("  Total"), "{stdout}");
    assert!(!output.stdout.contains(&0x1b), "{stdout}");

    // An admin's token from a file, with the newline an editor leaves.
    let file = setup.dir.path().join("admin.token");
    fs::write(&file, format!("{admin}\n")).expect("the token file can be written");
    let file = file.to_str().expect("a temporary path is text");
    let output = top(&["--url", &url, "--token-file", file], &[]);
    let (stdout, stderr) = texts(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(
        stdout.contains(&format!("127.0.0.1:{port} · admin")),
        "{stdout}"
    );
    assert!(shows_both(&stdout), "{stdout}");

    // A wrong token is refused, and never printed.
    let wrong = format!("zeal_v_{}", "W".repeat(43));
    let output = top(&args, &[("ZEAL_TOKEN", wrong.as_str())]);
    let (stdout, stderr) = texts(&output);
    assert_eq!(output.status.code(), Some(1), "{stdout}{stderr}");
    assert!(stderr.contains("the token was refused"), "{stderr}");
    assert!(
        !stderr.contains(&wrong) && !stdout.contains(&wrong),
        "{stderr}"
    );

    // A token on the command line is refused before anything is sent.
    let output = top(&["--url", &url, "--token", &admin], &[]);
    let (stdout, stderr) = texts(&output);
    assert_eq!(output.status.code(), Some(2), "{stdout}{stderr}");
    assert!(
        stderr.contains("never goes on the command line"),
        "{stderr}"
    );
    assert!(!stderr.contains(&admin), "{stderr}");

    let logged = setup.stderr();
    for secret in [&admin, &viewer, &wrong] {
        assert!(!logged.contains(&secret[7..]), "{logged}");
    }
    sigterm(&child);
    let status = wait(&mut child, Duration::from_secs(100));
    assert_eq!(status.code(), Some(0), "{}", setup.stderr());
}

#[test]
fn top_once_without_a_status_server_exits_1() {
    // Nothing runs, so nothing listens on the config's status port.
    let setup = Setup::new(0, "");
    let config = setup.config.to_str().expect("a temporary path is text");
    let output = top(&["--config", config], &[]);
    let (stdout, stderr) = texts(&output);
    assert_eq!(output.status.code(), Some(1), "{stdout}{stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    let addr = format!("127.0.0.1:{}", setup.port);
    assert!(stderr.contains(&addr), "{stderr}");
}
