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
        "follow        off",
        "perf          as launcher.json has it",
        "map           crawl as launcher.json has it, geoip off",
        "TimeoutStopSec=100",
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
    assert!(!saved.contains(ENV_URL), "{saved}");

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

    // A config that does not parse changes nothing.
    setup.write("colour = \"blue\"\n");
    sighup(&child);
    logged("unknown field `colour`");
    assert_eq!(states(&setup.status_until(|_| true)).len(), 3);

    // A file with no node left removes them all, their folders kept. Its new `[web] listen`
    // waits for no restart: with no admin token, the website is off before and after.
    setup.write("[web]\nlisten = \"\"\n");
    sighup(&child);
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
    setup.write(&format!("[web]\nadmin_token = \"{admin}\"\n"));
    sighup(&child);
    logged(
        "a new name, status_addr, revive, [releases], [map] geoip, [web] listen, or an \
         admin_token added or removed, waits for a restart",
    );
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

/// `GET /` on the website at `port`: its status line and its `Content-Security-Policy`.
fn website(port: u16) -> (String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the website listens");
    let request = format!("GET / HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .expect("the request is sent");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("an answer");
    let mut lines = answer.lines();
    let status = lines.next().unwrap_or_default().to_string();
    let csp = lines.find_map(|line| line.strip_prefix("content-security-policy: "));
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
    assert_eq!(status, "HTTP/1.1 200 OK", "{}", setup.stderr());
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
    assert_eq!(website(port).0, "HTTP/1.1 200 OK", "{}", setup.stderr());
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

/// The status line and the head of `request`, `method path` with `headers` and `body`, on the
/// website at `port` through `Host: localhost:<port>`.
fn ask_website(port: u16, method: &str, path: &str, headers: &str, body: &str) -> (String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the website listens");
    let len = body.len();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost:{port}\r\n{headers}Content-Length: {len}\r\n\
         Connection: close\r\n\r\n{body}"
    );
    stream
        .write_all(request.as_bytes())
        .expect("the request is sent");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("an answer");
    let head = answer
        .split("\r\n\r\n")
        .next()
        .unwrap_or_default()
        .to_string();
    (head.split(' ').nth(1).unwrap_or_default().to_string(), head)
}

/// A SIGHUP publishes the file's tokens before its new data_dir waits for a restart.
#[test]
fn sighup_rotates_the_tokens_even_when_a_new_data_dir_waits_for_a_restart() {
    let setup = Setup::new(0, "");
    let [port] = free_ports(1)[..] else {
        unreachable!("one port")
    };
    let (old, new) = (
        format!("zeal_a_{}", "o".repeat(43)),
        format!("zeal_a_{}", "n".repeat(43)),
    );
    let web = |token: &str| {
        let hash = token_hash(token);
        format!("[web]\nlisten = \"127.0.0.1:{port}\"\nadmin_token = \"{hash}\"\n")
    };
    setup.write(&web(&old));
    let (mut child, notify) = setup.run("ok");
    assert_eq!(next(&notify), "READY=1", "{}", setup.stderr());
    let sign_in = |token: &str| {
        let origin =
            format!("Origin: http://localhost:{port}\r\nContent-Type: application/json\r\n");
        let body = format!("{{\"token\":\"{token}\"}}");
        let (status, head) = ask_website(port, "POST", "/api/v1/login", &origin, &body);
        let set = head
            .lines()
            .find_map(|line| line.strip_prefix("set-cookie: "));
        (
            status,
            set.and_then(|set| set.split(';').next())
                .unwrap_or_default()
                .to_string(),
        )
    };
    let session = |cookie: &str| {
        let cookie = format!("Cookie: {cookie}\r\n");
        ask_website(port, "GET", "/api/v1/session", &cookie, "").0
    };
    let (status, cookie) = sign_in(&old);
    assert_eq!(status, "204", "{}", setup.stderr());
    assert!(cookie.starts_with(&format!("zeal-{port}=")), "{cookie}");
    assert_eq!(session(&cookie), "200");

    let moved = setup.dir.path().join("moved");
    let status_addr = format!("status_addr = \"127.0.0.1:{}\"", setup.port);
    let text = format!(
        "data_dir = {moved:?}\nname = \"bench\"\n{status_addr}\n{}",
        web(&new)
    );
    fs::write(&setup.config, text).expect("the config can be written");
    sighup(&child);
    let waits = format!("a new data_dir, {}, waits for a restart", moved.display());
    let deadline = Instant::now() + Duration::from_secs(30);
    while !setup.stderr().contains(&waits) {
        assert!(Instant::now() < deadline, "{}", setup.stderr());
        std::thread::sleep(Duration::from_millis(200));
    }
    let logged = setup.stderr();
    assert!(logged.contains("web: tokens reloaded"), "{logged}");
    assert!(logged.contains("web: s1 admin signed in"), "{logged}");
    assert_eq!(session(&cookie), "401");
    assert_eq!(sign_in(&old).0, "401");
    let (status, fresh) = sign_in(&new);
    assert_eq!((status.as_str(), session(&fresh).as_str()), ("204", "200"));
    for secret in [
        &old[7..],
        &new[7..],
        cookie.split('=').nth(1).unwrap_or("none"),
    ] {
        assert!(!setup.stderr().contains(secret), "{secret}");
    }
    sigterm(&child);
    assert_eq!(
        wait(&mut child, Duration::from_secs(60)).code(),
        Some(0),
        "{}",
        setup.stderr()
    );
}
