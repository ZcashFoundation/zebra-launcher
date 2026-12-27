//! The desktop's commands over HTTP (docs/WEB.md, "Commands"): which are routed, the role each
//! needs, and each one run on Zeal's handles as src-tauri's commands.rs runs it.

use std::{
    fmt::Display,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use launcher_core::{
    apply::{apply_error, apply_gated},
    config, diagnostics, firstrun,
    follow::FollowConfig,
    impls,
    nodes::{self, NodeSpec},
    paths::Paths,
    settings::apply_from_ui,
    supervisor::StartOptions,
    tick::{TickBuilder, unix_ms},
    zeal::{BUNDLED_REFUSED, Headless, Zeal},
};
use launcher_types::{
    ApplyErrorKind, LogLine, MAX_NODES, Network, NodeDataDirChoice, NodeDraft, NodeEvent, NodeId,
    NodeKind, NodeProgram, NodeUpdate, Settings,
    history::Span,
    map::GeoCmd,
    peers::PeersQuery,
    web::{FileOwns, Role, WRITES, WebPoll},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{sync::mpsc::error::TrySendError, task::spawn_blocking, time::timeout};

use crate::config::{Config, clash};

/// The most `log_history` answers, in bytes of JSON: at least one line, though.
const LOG_ANSWER: usize = 256 * 1024;
/// What `headless.toml` names is the file's (docs/WEB.md, "What headless.toml owns"): 422.
const DECLARED: &str = "declared in headless.toml: edit the file and reload";
const FOLLOWED: &str = "made by headless.toml's [releases] follow, which removes it when its \
                        release leaves the window";
const LISTENS: &str = "the website listens there: give the status server another address";
/// The longest `free_space` waits for a volume's free space.
const FREE_SPACE_LIMIT: Duration = Duration::from_secs(5);

macro_rules! commands {
    ($($name:ident $variant:ident $role:ident,)*) => {
        /// A command the website routes.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum WebCmd {
            $($variant,)*
        }

        impl WebCmd {
            #[cfg(test)]
            pub const ALL: &[Self] = &[$(Self::$variant,)*];

            /// The command named `name`, if the website routes it.
            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $(stringify!($name) => Some(Self::$variant),)*
                    _ => None,
                }
            }

            /// The role it needs, and whether it changes something: a write ([`WRITES`], which
            /// the page reads too), whose pool the stop drains.
            pub fn need(self) -> (Role, bool) {
                match self {
                    $(Self::$variant => (Role::$role, WRITES.contains(&stringify!($name))),)*
                }
            }
        }
    };
}

commands! {
    list_nodes ListNodes Viewer,
    get_status GetStatus Viewer,
    log_history LogHistory Viewer,
    read_config ReadConfig Viewer,
    get_settings GetSettings Viewer,
    get_node_peers GetNodePeers Viewer,
    get_peers GetPeers Viewer,
    get_origins GetOrigins Viewer,
    get_series GetSeries Viewer,
    compare_nodes CompareNodes Viewer,
    get_peer_history GetPeerHistory Viewer,
    get_herd GetHerd Viewer,
    get_status_doc GetStatusDoc Viewer,
    get_perf_view GetPerfView Viewer,
    list_releases ListReleases Viewer,
    node_ids_with_files NodeIdsWithFiles Viewer,
    web_poll WebPoll Viewer,
    add_node AddNode Admin,
    update_node UpdateNode Admin,
    remove_node RemoveNode Admin,
    start_node StartNode Admin,
    start_node_killing_stale StartNodeKillingStale Admin,
    stop_node StopNode Admin,
    restart_node RestartNode Admin,
    apply_config ApplyConfig Admin,
    reset_config ResetConfig Admin,
    set_settings SetSettings Admin,
    choose_data_dir ChooseDataDir Admin,
    delete_node_data DeleteNodeData Admin,
    fetch_release FetchRelease Admin,
    refresh_releases RefreshReleases Admin,
    geoip Geoip Admin,
    check_program CheckProgram Admin,
    free_space FreeSpace Admin,
}

impl WebCmd {
    /// The largest body it takes: a zebrad.toml is a few KB.
    pub fn max_body(self) -> usize {
        16 * 1024 * if self == Self::ApplyConfig { 4 } else { 1 }
    }

    /// Whether it reads the history on the Recorder's one thread, which every session shares.
    pub fn history(self) -> bool {
        self == Self::GetSeries || self == Self::CompareNodes || self == Self::GetPeerHistory
    }
}

/// A command's arguments, Tauri's camelCase object: each command takes the fields it has, and
/// other keys are ignored, as Tauri ignores them. `kind` is a `NodeKind`, or `get_series`'
/// `SeriesKind`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Args {
    pub node: Option<NodeId>,
    since: Option<u64>,
    draft: Option<NodeDraft>,
    update: Option<NodeUpdate>,
    delete_data: Option<bool>,
    text: Option<String>,
    token: Option<String>,
    settings: Option<Settings>,
    query: Option<PeersQuery>,
    network: Option<Network>,
    action: Option<GeoCmd>,
    nodes: Option<Vec<String>>,
    kind: Option<serde_json::Value>,
    span: Option<Span>,
    range_secs: Option<u64>,
    alerts: Option<bool>,
    path: Option<String>,
    tag: Option<String>,
}

/// Why a command gave no value: arguments it cannot take (400), or its error as Tauri rejects
/// with it, as JSON (422).
pub enum Fail {
    Bad,
    Said(Vec<u8>),
}

impl<E: Display> From<E> for Fail {
    fn from(err: E) -> Self {
        Self::Said(json_of(&err.to_string()))
    }
}

pub fn json_of(value: &impl Serialize) -> Vec<u8> {
    serde_json::to_vec(value).expect("the answers' types have no map with keys JSON refuses")
}

fn json(value: impl Serialize) -> Done {
    Ok(json_of(&value))
}

fn ok(result: Result<impl Serialize, impl Display>) -> Done {
    json(result?)
}

fn has<T>(field: Option<T>) -> Result<T, Fail> {
    field.ok_or(Fail::Bad)
}

fn kind<T: DeserializeOwned>(kind: Option<serde_json::Value>) -> Result<T, Fail> {
    serde_json::from_value(has(kind)?).map_err(|_| Fail::Bad)
}

/// What answers a command once it has run: its value's JSON, or why not.
pub type Done = Result<Vec<u8>, Fail>;

/// Runs `cmd` with `a` for a session of `role` on `zeal`, whose directories are `paths`, with
/// `file` the `headless.toml` applied and `started` the one Zeal started with, whose follow mode
/// and GeoIP table run until a restart.
pub async fn run(
    cmd: WebCmd,
    a: Args,
    role: Role,
    zeal: &Zeal,
    paths: &Paths,
    file: Arc<Config>,
    started: &Config,
) -> Done {
    use WebCmd::*;
    let (registry, recorder) = (&zeal.registry, &zeal.recorder);
    let id = || a.node.as_ref().ok_or(Fail::Bad);
    let node = || Ok::<_, Fail>(registry.node(id()?)?);
    let unanswered = "the history recorder did not answer";
    let follow = &started.zeal.follow;
    match cmd {
        ListNodes => json(registry.infos()),
        GetStatus => json(node()?.supervisor.status()),
        // As the desktop's stream starts: a gap marker for the lines the ring lost, and the
        // whole ring for a `since` past its newest line (a node made again).
        LogHistory => {
            let subscription = node()?.supervisor.subscribe().await?;
            Ok(cut(&subscription.from_seq(has(a.since)?).history, role))
        }
        ReadConfig => {
            let paths = node()?.paths;
            let mut doc = spawn_blocking(move || config::read(&paths)).await??;
            // A viewer sees no credential, such as Zakura's node key, and cannot apply the text.
            if role == Role::Viewer {
                (doc.text, doc.token) = (diagnostics::redact_config(&doc.text), String::new());
            }
            json(doc)
        }
        GetSettings => json(blank(zeal.settings.current())),
        GetNodePeers => {
            node()?;
            json(zeal.peers.node_peers(id()?).await?)
        }
        GetPeers => json(zeal.peers_report(has(a.query)?).await?),
        GetOrigins => {
            let (network, since) = (has(a.network)?, has(a.since)?);
            json(zeal.origins.view.borrow().origins(network, since))
        }
        GetSeries => {
            let (kind, span) = (kind(a.kind)?, has(a.span)?);
            let series = recorder.series(names(a.nodes)?, kind, span, a.since);
            json(series.await.ok_or(unanswered)?)
        }
        CompareNodes => json(recorder.compare(names(a.nodes)?).await.ok_or(unanswered)?),
        GetPeerHistory => {
            let history = zeal.peer_history(has(a.network)?, a.range_secs, a.since);
            json(history.await.ok_or(unanswered)?)
        }
        GetHerd => json(zeal.herd.views()),
        GetStatusDoc => json(zeal.status_doc(has(a.alerts)?)),
        GetPerfView => json(zeal.perf_view(has(a.network)?, a.since)),
        ListReleases => json(zeal.releases_of(kind::<NodeKind>(a.kind)?)),
        NodeIdsWithFiles => {
            let paths = paths.clone();
            json(spawn_blocking(move || nodes::ids_with_files(&paths)).await?)
        }
        WebPoll => json(poll(zeal, file_owns(zeal, &file, started))),
        AddNode => {
            let draft = has(a.draft)?;
            bundled(draft.program.channel())?;
            json(registry.add(draft).await?)
        }
        UpdateNode => {
            let (update, spec) = (has(a.update)?, node()?.spec());
            bundled(update.program.as_ref().and_then(NodeProgram::channel))?;
            if update.program.as_ref().is_some_and(|p| *p != spec.program)
                || update.ports.as_ref().is_some_and(|p| *p != spec.ports)
                || update.network.is_some_and(|n| n != spec.network)
                || update.autostart.is_some_and(|on| !on && spec.autostart)
            {
                owned(&spec, &file.zeal, follow)?;
            }
            json(registry.update(id()?, update).await?)
        }
        RemoveNode => {
            owned(&node()?.spec(), &file.zeal, follow)?;
            json(registry.remove(id()?, has(a.delete_data)?).await?)
        }
        StartNode | StartNodeKillingStale => {
            let kill_stale = cmd == StartNodeKillingStale;
            let options = StartOptions {
                kill_stale,
                ..StartOptions::default()
            };
            ok(node()?.start(&zeal.settings.current(), options).await)
        }
        StopNode => ok(node()?.supervisor.stop().await),
        RestartNode => ok(node()?.restart(&zeal.settings.current()).await),
        ApplyConfig => {
            let (id, text, token) = (id()?, has(a.text)?, has(a.token)?);
            let applied = match registry.node(id) {
                Ok(handle) => apply_gated(handle, text, token).await,
                Err(err) => Err(apply_error(ApplyErrorKind::Internal, err)),
            };
            applied
                .map(|outcome| json_of(&outcome))
                .map_err(|err| Fail::Said(json_of(&err)))
        }
        ResetConfig => json(registry.reset_config(id()?).await?),
        SetSettings => {
            let incoming = has(a.settings)?;
            check_settings(&file, &zeal.settings.current(), &incoming)?;
            // Over the settings as the actor holds them then: a reload meanwhile keeps its keys.
            let saved = zeal.settings.update(move |current| {
                let next = kept(&file.zeal, current, incoming);
                apply_from_ui(current, next);
            });
            json(blank(saved.await?))
        }
        ChooseDataDir => {
            owned(&node()?.spec(), &file.zeal, follow)?;
            let (node, free_bytes) = registry.choose_data_dir(id()?, &has(a.path)?).await?;
            json(NodeDataDirChoice { node, free_bytes })
        }
        DeleteNodeData => json(registry.delete_data(id()?).await?),
        FetchRelease => {
            let fetched = zeal.releases.fetch(kind(a.kind)?, &has(a.tag)?).await;
            ok(fetched.map(drop))
        }
        RefreshReleases => ok(zeal.releases.refresh().await),
        Geoip => match has(a.action)? {
            GeoCmd::Cancel if started.geoip => Err(DECLARED.into()),
            action => match zeal.geo.cmds.try_send(action) {
                Err(TrySendError::Closed(_)) => Err("the GeoIP task has stopped".into()),
                // Full only while the table builds, which drops the commands sent meanwhile.
                Ok(()) | Err(TrySendError::Full(_)) => json(()),
            },
        },
        CheckProgram => {
            let path = PathBuf::from(has(a.path)?);
            json(impls::check_program(kind(a.kind)?, path, impls::VERSION_LIMIT).await?)
        }
        FreeSpace => {
            let path = PathBuf::from(has(a.path)?);
            json(free_space(path, FREE_SPACE_LIMIT, firstrun::free_space).await)
        }
    }
}

/// The free bytes of `path`'s volume by `read`, when `path` is absolute and `read` answers within
/// `limit`. A hung mount (an NFS server that stopped answering) keeps its blocking thread, not
/// the command, so the command's read permit goes back.
pub(super) async fn free_space(
    path: PathBuf,
    limit: Duration,
    read: fn(&Path) -> io::Result<u64>,
) -> Option<u64> {
    if !path.is_absolute() {
        return None;
    }
    let shown = path.display().to_string();
    match timeout(limit, spawn_blocking(move || read(&path).ok())).await {
        Ok(read) => read.ok().flatten(),
        Err(_) => {
            tracing::warn!(
                path = shown,
                "free space not read within {limit:?}: its volume may hang"
            );
            None
        }
    }
}

/// A bundled zebrad's `channel`, which only `zeal::start` would refuse: at the next start.
fn bundled(channel: Option<impl Sized>) -> Result<(), Fail> {
    channel.map_or(Ok(()), |_| Err(BUNDLED_REFUSED.into()))
}

/// Refuses removing `node`, moving its data folder, changing its program, ports or network, or
/// turning off its start at launch, when the file made it and the applied `file` still names it (a reload's removal may
/// have failed), or `follow` made it and still runs its kind on its network.
fn owned(node: &NodeSpec, file: &Headless, follow: &FollowConfig) -> Result<(), Fail> {
    let runs = follow.kinds.contains(&node.kind) && follow.network == node.network;
    let named = node.from_file && file.nodes.iter().any(|n| n.id == node.id);
    match (named, node.followed && runs) {
        (true, _) => Err(DECLARED.into()),
        (_, true) => Err(FOLLOWED.into()),
        _ => Ok(()),
    }
}

/// Refuses `incoming` when it changes from `current` a key `file` sets, or moves the status
/// server to the website's address.
fn check_settings(file: &Config, current: &Settings, incoming: &Settings) -> Result<(), Fail> {
    let (sets, sets_none) = (&file.zeal, &Headless::default());
    if kept(sets, current, incoming.clone()) != kept(sets_none, current, incoming.clone()) {
        return Err(DECLARED.into());
    }
    let to = incoming.status_addr;
    let clashes = to.zip(file.web.listen).is_some_and(|(a, b)| clash(a, b));
    if clashes && to != current.status_addr {
        return Err(LISTENS.into());
    }
    Ok(())
}

/// `settings` with what the website never changes as `current` has it: the alert URLs, and
/// each key `file` sets.
fn kept(file: &Headless, current: &Settings, mut settings: Settings) -> Settings {
    let alerts = &current.alerts;
    let urls = (alerts.webhook_url.clone(), alerts.heartbeat_url.clone());
    if file.alerts.is_some() {
        settings.alerts = alerts.clone();
    }
    (settings.alerts.webhook_url, settings.alerts.heartbeat_url) = urls;
    if file.status_addr.is_some() {
        settings.status_addr = current.status_addr;
    }
    if file.perf.is_some() {
        settings.perf = current.perf.clone();
    }
    if file.crawl.is_some() {
        settings.crawl_network = current.crawl_network;
    }
    settings
}

/// `settings` with no alert URL: they often hold a token, and the website never serves one.
fn blank(mut settings: Settings) -> Settings {
    (settings.alerts.webhook_url, settings.alerts.heartbeat_url) = (None, None);
    settings
}

/// `nodes`, unless they name more than [`MAX_NODES`] + 2 (`zeal` and `machine`) once each:
/// each is a series the Recorder's thread builds, and it would answer only the first.
fn names(nodes: Option<Vec<String>>) -> Result<Vec<String>, Fail> {
    let nodes = has(nodes)?;
    let mut seen: Vec<&String> = Vec::new();
    for name in &nodes {
        if !seen.contains(&name) {
            seen.push(name);
        }
        if seen.len() > MAX_NODES + 2 {
            return Err(Fail::Bad);
        }
    }
    Ok(nodes)
}

/// `lines` as a JSON list of at most [`LOG_ANSWER`] bytes, but at least one line. A viewer's
/// lines have their credentials redacted, as diagnostics redacts a log: a TOML parse error
/// quotes the line of the config it refused, which may hold Zakura's node key.
fn cut(lines: &[Arc<LogLine>], role: Role) -> Vec<u8> {
    let mut list = b"[".to_vec();
    for line in lines {
        let json = if role == Role::Viewer {
            let message = diagnostics::redact_lines(&line.message);
            json_of(&LogLine {
                message,
                ..LogLine::clone(line)
            })
        } else {
            json_of(&**line)
        };
        if list.len() > 1 {
            if list.len() + json.len() + 2 > LOG_ANSWER {
                break;
            }
            list.push(b',');
        }
        list.extend(json);
    }
    list.push(b']');
    list
}

/// What `file`, the `headless.toml` applied, owns now, with `started`'s follow mode and GeoIP:
/// what [`owned`] and [`check_settings`] refuse, which the page shows read-only.
fn file_owns(zeal: &Zeal, file: &Config, started: &Config) -> FileOwns {
    let specs = zeal
        .registry
        .nodes()
        .iter()
        .map(|node| node.spec())
        .collect();
    owns(specs, file, started)
}

/// [`file_owns`] of the nodes `specs`.
fn owns(specs: Vec<NodeSpec>, file: &Config, started: &Config) -> FileOwns {
    let follow = &started.zeal.follow;
    let sets = &file.zeal;
    FileOwns {
        nodes: (specs.into_iter())
            .filter(|spec| owned(spec, sets, follow).is_err())
            .map(|spec| spec.id)
            .collect(),
        status_addr: sets.status_addr.is_some(),
        alerts: sets.alerts.is_some(),
        perf: sets.perf.is_some(),
        crawl: sets.crawl.is_some(),
        geoip: started.geoip,
    }
}

/// `web_poll`'s answer: the list, each node's status, the herds, a full tick and what the file
/// `owns`, now.
fn poll(zeal: &Zeal, owns: FileOwns) -> WebPoll {
    let registry = &zeal.registry;
    let statuses = (registry.nodes().iter())
        .map(|node| NodeEvent {
            node: node.id.clone(),
            value: node.supervisor.status(),
        })
        .collect();
    let (nodes, machine) = (registry.watch_nodes(), zeal.machine.clone());
    WebPoll {
        server_now_ms: unix_ms(SystemTime::now()),
        nodes: registry.infos(),
        statuses,
        herds: zeal.herd.views(),
        tick: TickBuilder::new(nodes, machine, registry.hub().zeal()).build(true),
        owns,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_series_takes_10_names_once_each_and_refuses_11() {
        let named = |list: &[&str]| names(Some(list.iter().map(|n| n.to_string()).collect()));
        let ten = ["1", "2", "3", "4", "5", "6", "7", "8", "zeal", "machine"];
        let repeated: Vec<&str> = ten.iter().chain(&ten).chain(&ten).copied().collect();
        assert_eq!(named(&repeated).ok().map(|n| n.len()), Some(30));
        assert!(matches!(
            named(&[&ten[..], &["9"]].concat()),
            Err(Fail::Bad)
        ));
        assert!(matches!(names(None), Err(Fail::Bad)));
    }

    #[test]
    fn a_log_answer_stops_at_256_kib_but_holds_one_line() {
        let line = |seq, kib: usize| {
            let mut line = LogLine::gap_marker(0, seq);
            line.message = "x".repeat(kib * 1024);
            Arc::new(line)
        };
        let lines = |answer: Vec<u8>| -> Vec<u64> {
            let list: Vec<LogLine> = serde_json::from_slice(&answer).expect("a list of lines");
            list.iter().map(|line| line.seq).collect()
        };
        let three = [line(1, 100), line(2, 100), line(3, 100)];
        let answer = cut(&three, Role::Admin);
        assert!(answer.len() <= LOG_ANSWER, "{}", answer.len());
        assert_eq!(lines(answer), [1, 2]);
        assert_eq!(lines(cut(&three[2..], Role::Admin)), [3]);
        let large = [line(4, 300), line(5, 1)];
        assert_eq!(lines(cut(&large, Role::Admin)), [4]);
        assert_eq!(cut(&[], Role::Admin), b"[]");
    }

    /// A viewer sees no credential a node's log quotes, such as the line of its config a TOML
    /// parse error prints; an admin sees the lines as the node printed them.
    #[test]
    fn a_viewer_gets_node_logs_with_credentials_redacted() {
        let line = |seq, message: &str| {
            let mut line = LogLine::gap_marker(0, seq);
            line.message = message.into();
            Arc::new(line)
        };
        let ring = [
            line(1, "3 | zakura_node_secret_key = \"SECRET\""),
            line(2, "x secret=s3"),
            line(3, "synced"),
        ];
        let text = |role| String::from_utf8(cut(&ring, role)).expect("JSON is UTF-8");
        let viewer = text(Role::Viewer);
        assert!(
            !viewer.contains("SECRET") && !viewer.contains("s3"),
            "{viewer}"
        );
        assert!(
            viewer.contains("synced") && viewer.contains("[redacted]"),
            "{viewer}"
        );
        let admin = text(Role::Admin);
        assert!(admin.contains("SECRET") && admin.contains("s3"), "{admin}");
    }

    /// The error a refusal gives, as text.
    fn said(refused: Result<(), Fail>) -> String {
        match refused {
            Err(Fail::Said(json)) => serde_json::from_slice(&json).expect("a JSON string"),
            Err(Fail::Bad) => "400".into(),
            Ok(()) => "accepted".into(),
        }
    }

    /// A node follow mode made is the file's only while follow mode runs its kind on its
    /// network: off, or following another kind or network, it leaves the node to the website.
    #[test]
    fn a_node_of_the_file_or_of_follow_mode_is_the_files() {
        let mut node = NodeSpec::first(Network::Testnet);
        let named = Headless::default();
        let follow = FollowConfig {
            kinds: vec![NodeKind::Zebrad],
            network: Network::Testnet,
            ..FollowConfig::default()
        };
        assert_eq!(said(owned(&node, &named, &follow)), "accepted");
        node.followed = true;
        assert_eq!(
            said(owned(&node, &named, &follow)),
            "made by headless.toml's [releases] follow, which removes it when its release leaves \
             the window"
        );
        let elsewhere = FollowConfig {
            network: Network::Mainnet,
            ..follow.clone()
        };
        let zakura = FollowConfig {
            kinds: vec![NodeKind::Zakura],
            ..follow.clone()
        };
        for orphaned in [FollowConfig::default(), elsewhere, zakura] {
            assert_eq!(
                said(owned(&node, &named, &orphaned)),
                "accepted",
                "{orphaned:?}"
            );
        }
        node.from_file = true;
        let named = Headless {
            nodes: vec![node.clone()],
            ..Headless::default()
        };
        for follow in [follow, FollowConfig::default()] {
            assert_eq!(
                said(owned(&node, &named, &follow)),
                "declared in headless.toml: edit the file and reload"
            );
        }
    }

    /// A node the applied file no longer names is the website's, though the reload that dropped
    /// it could not remove it (it was starting): the edit is made, and the website may finish it.
    #[test]
    fn a_node_the_applied_file_no_longer_names_is_the_websites() {
        let mut node = NodeSpec::first(Network::Testnet);
        node.from_file = true;
        let follow = FollowConfig::default();
        let named = Headless {
            nodes: vec![node.clone()],
            ..Headless::default()
        };
        assert_eq!(
            said(owned(&node, &named, &follow)),
            "declared in headless.toml: edit the file and reload"
        );
        let dropped = Headless::default();
        assert_eq!(said(owned(&node, &dropped, &follow)), "accepted");
    }

    /// The `headless.toml` of `text`, from a folder that is gone once it is read.
    fn file(text: &str) -> Config {
        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("headless.toml");
        let data = dir.path().join("data");
        std::fs::write(&path, format!("data_dir = {data:?}\n{text}")).expect("it is written");
        crate::config::load(&path).expect("it loads")
    }

    #[test]
    fn a_setting_the_file_sets_or_the_websites_address_is_refused() {
        let declared = "declared in headless.toml: edit the file and reload";
        let hook = "[alerts]\nwebhook_url = \"http://127.0.0.1:9/hook\"\n";
        let sets = file(&format!(
            "status_addr = \"127.0.0.1:9900\"\n[map]\ncrawl = false\n[perf]\n{hook}"
        ));
        let mut current = Settings::default();
        sets.zeal
            .reconcile(&mut current, &mut Vec::new())
            .expect("it fits");
        let changed = |change: fn(&mut Settings)| {
            let mut incoming = blank(current.clone());
            change(&mut incoming);
            incoming
        };
        let crawl = changed(|s| s.crawl_network = true);
        assert_eq!(said(check_settings(&sets, &current, &crawl)), declared);
        assert_eq!(
            said(check_settings(&file(""), &current, &crawl)),
            "accepted"
        );
        for incoming in [
            changed(|s| s.status_addr = None),
            changed(|s| s.perf.enabled = false),
            changed(|s| s.alerts.digest = !s.alerts.digest),
        ] {
            assert_eq!(said(check_settings(&sets, &current, &incoming)), declared);
        }
        // The keys the file leaves out are the website's; the URLs it never sends are kept.
        let theme = changed(|s| s.theme = launcher_types::Theme::Dark);
        assert_eq!(said(check_settings(&sets, &current, &theme)), "accepted");
        let kept = kept(&sets.zeal, &current, theme);
        assert_eq!(kept.alerts, current.alerts);

        // `[web] listen` is 127.0.0.1:9901 by default.
        let listen = changed(|s| s.status_addr = "127.0.0.1:9901".parse().ok());
        assert_eq!(
            said(check_settings(&file(""), &current, &listen)),
            "the website listens there: give the status server another address"
        );
        let elsewhere = changed(|s| s.status_addr = "127.0.0.1:9902".parse().ok());
        assert_eq!(
            said(check_settings(&file(""), &current, &elsewhere)),
            "accepted"
        );
    }

    /// The status server cannot listen on the website's port where either listens on every
    /// address: Linux refuses a wildcard beside a specific address on one port.
    #[test]
    fn a_status_addr_on_the_websites_port_through_a_wildcard_is_refused() {
        let listens = "the website listens there: give the status server another address";
        let current = Settings::default();
        let to = |addr: &str| Settings {
            status_addr: addr.parse().ok(),
            ..current.clone()
        };
        let wildcard = file("[web]\nlisten = \"0.0.0.0:9901\"\n");
        for addr in ["127.0.0.1:9901", "0.0.0.0:9901", "[::]:9901"] {
            let refused = check_settings(&wildcard, &current, &to(addr));
            assert_eq!(said(refused), listens, "{addr}");
        }
        // `[web] listen` is 127.0.0.1:9901 by default.
        for addr in ["0.0.0.0:9901", "[::]:9901"] {
            let refused = check_settings(&file(""), &current, &to(addr));
            assert_eq!(said(refused), listens, "{addr}");
        }
        for (web, addr) in [("", "127.0.0.2:9901"), ("", "0.0.0.0:9902")] {
            let accepted = check_settings(&file(web), &current, &to(addr));
            assert_eq!(said(accepted), "accepted", "{addr}");
        }
    }

    /// The page shows read-only exactly what the server refuses: a flag for each key the file
    /// sets, and for each node it names or follow mode runs.
    #[test]
    fn the_file_owns_what_the_website_refuses() {
        let none = file("");
        let all = file(
            "status_addr = \"127.0.0.1:9900\"\n[alerts]\ndigest = true\n[perf]\n\
             [map]\ncrawl = true\ngeoip = true\n",
        );
        assert_eq!(owns(Vec::new(), &none, &none), FileOwns::default());
        let flags = owns(Vec::new(), &all, &all);
        assert!(flags.status_addr && flags.alerts && flags.perf && flags.crawl && flags.geoip);
        // GeoIP is the started file's: a reload that sets it waits for a restart.
        assert!(!owns(Vec::new(), &all, &none).geoip);

        let mut current = Settings::default();
        all.zeal
            .reconcile(&mut current, &mut Vec::new())
            .expect("it fits");
        // A flag, and the change to the setting it covers.
        type Change = (fn(&FileOwns) -> bool, fn(&mut Settings));
        let changes: [Change; 4] = [
            (|o| o.status_addr, |s| s.status_addr = None),
            (|o| o.alerts, |s| s.alerts.digest = !s.alerts.digest),
            (|o| o.perf, |s| s.perf.enabled = !s.perf.enabled),
            (|o| o.crawl, |s| s.crawl_network = !s.crawl_network),
        ];
        for (config, refuses) in [(&none, false), (&all, true)] {
            let flags = owns(Vec::new(), config, config);
            for (flag, change) in changes {
                let mut incoming = blank(current.clone());
                change(&mut incoming);
                let refused = said(check_settings(config, &current, &incoming)) != "accepted";
                assert_eq!((flag(&flags), refused), (refuses, refuses));
            }
        }

        let mut named = NodeSpec::first(Network::Testnet);
        named.from_file = true;
        let website = NodeSpec {
            id: NodeId::new("zakura-testnet").expect("a valid id"),
            ..NodeSpec::first(Network::Testnet)
        };
        let mut config = file("");
        config.zeal.nodes = vec![named.clone()];
        let specs = vec![named.clone(), website.clone()];
        let flags = owns(specs.clone(), &config, &config);
        assert_eq!(flags.nodes, [named.id.clone()]);
        for spec in &specs {
            let refused = owned(spec, &config.zeal, &config.zeal.follow).is_err();
            assert_eq!(flags.node(&spec.id), refused, "{}", spec.id);
        }
    }

    #[test]
    fn the_settings_served_have_no_alert_url() {
        let mut settings = Settings::default();
        settings.alerts.webhook_url = Some("https://hooks.example/SECRET".into());
        settings.alerts.heartbeat_url = Some("https://beat.example/SECRET".into());
        let json = String::from_utf8(json_of(&blank(settings))).expect("utf-8");
        assert!(!json.contains("SECRET"), "{json}");
    }
}
