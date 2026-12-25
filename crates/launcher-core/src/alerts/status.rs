//! [`build`] makes the status document ([`StatusDoc`], docs/ALERTS.md "Status document") from
//! what the rules see and what Zeal knows besides. It does no I/O and reads no clock, so the
//! website can serve the same document. Nothing a node or the system wrote enters it but a
//! node's name, version and program, and the alerts' typed texts: never their `detail`.

use launcher_types::{
    LogCounts, Network, NodeInfo, NodeKind, NodeProgram, Phase, Status, VolumeUsage,
    alerts::Alert,
    herd::{HerdState, HerdView},
    history::{self, ReadyWindow, Row, ZEAL},
    map::P2pCost,
    status::{
        BookStatus, DayStatus, Divergent, Efficiency, EosStatus, LifetimeStatus, LogStatus,
        MAX_ALERTS, Mode, NetworkStatus, NodeStatus, NowStatus, PeerSetStatus, PerBlock,
        ProgramStatus, SplitStatus, StatusDoc, SyncStatus, VolumeStatus, WebhookStatus, ZealStatus,
    },
    unix_secs,
};
use sha2::{Digest, Sha256};

use super::rules::{LoadAt, NodeObs, RuleState, SyncRecord, fresh, sample};
use crate::{
    perf::{summary::PerfPages, tracker::index},
    recorder::{Latest, Recent},
};

/// What [`build`] reads.
pub struct Inputs<'a> {
    /// The wall clock, in Unix seconds.
    pub now: u64,
    pub version: &'a str,
    pub mode: Mode,
    pub name: &'a str,
    pub started_at: u64,
    /// The webhook's queue, with its URL's hash.
    pub webhook: Option<WebhookStatus>,
    pub nodes: Vec<(&'a NodeObs, &'a NodeIn)>,
    pub herds: &'a [HerdView],
    pub volumes: &'a [VolumeUsage],
    pub rules: &'a RuleState,
    pub latest: &'a Latest,
    /// The alerts raised, oldest first.
    pub alerts: &'a [Alert],
    /// Each network's perf figures, on its page.
    pub perf: &'a PerfPages,
    /// The crawler's cost, while Network crawling is on.
    pub p2p: Option<P2pCost>,
}

/// What the document shows of a node besides what the rules see.
pub struct NodeIn {
    pub info: NodeInfo,
    pub status: Status,
    pub logs: LogCounts,
    pub pruned: bool,
    /// The most memory its current run used ([`launcher_types::NodeResources`]).
    pub peak_rss: Option<u64>,
    /// Its main process's soft limit of open files, from the same sample.
    pub fd_limit: Option<u32>,
}

/// The status document of `i`.
pub fn build(i: &Inputs) -> StatusDoc {
    let nodes: Vec<NodeStatus> = i.nodes.iter().map(|&(obs, n)| node(i, obs, n)).collect();
    let zeal = i.latest.get(ZEAL);
    let networks = [Network::Mainnet, Network::Testnet].into_iter();
    let networks = networks.filter(|&net| nodes.iter().any(|n| n.network == net));
    let mut alerts = i.alerts[i.alerts.len().saturating_sub(MAX_ALERTS)..].to_vec();
    alerts.iter_mut().for_each(|a| a.detail = None);
    StatusDoc {
        zeal: ZealStatus {
            version: i.version.to_owned(),
            mode: i.mode,
            name: i.name.to_owned(),
            started_at: i.started_at,
            cpu_cores: zeal.and_then(|r| r.cpu_cores(r.min1)),
            rss: zeal.map(|r| r.now.rss),
            written_bps: zeal
                .and_then(|r| r.io_rate(r.min1, |r| r.written))
                .map(whole),
            requests_per_min: nodes
                .iter()
                .filter_map(|n| n.zeal_requests_per_min)
                .reduce(u64::saturating_add),
            webhook: i.webhook.clone(),
            p2p: i.p2p,
        },
        updated_at: i.now,
        volumes: i.volumes.iter().map(volume).collect(),
        networks: networks.map(|net| network(i, net)).collect(),
        nodes,
        alerts,
    }
}

/// The first 8 hex digits of `url`'s sha256.
pub fn url_hash(url: &str) -> String {
    let digest = Sha256::digest(url.as_bytes());
    digest[..4].iter().map(|b| format!("{b:02x}")).collect()
}

fn volume(v: &VolumeUsage) -> VolumeStatus {
    let (mount, free, total) = (v.label.clone(), v.free_bytes, v.total_bytes);
    VolumeStatus { mount, free, total }
}

fn network(i: &Inputs, network: Network) -> NetworkStatus {
    let herd = i.herds.iter().find(|h| h.network == network);
    let ours = i
        .nodes
        .iter()
        .map(|(obs, _)| obs)
        .filter(|n| n.network == network);
    let tips = ours.clone().filter(|n| n.phase.is_active());
    let tips = tips.filter_map(|n| fresh(n, i.now)?.best.clone());
    let open = |n: &&NodeObs| i.rules.open.contains(&format!("unreachable/{}", n.id));
    let splits = herd.map_or(&[][..], |h| &h.splits).iter().map(|s| {
        let (height, a, b) = s.first_divergent.clone();
        SplitStatus {
            a: s.a.clone(),
            b: s.b.clone(),
            last_common: s.last_common.clone(),
            first_divergent: Divergent { height, a, b },
            past_rollback: s.past_rollback,
            since: i.rules.split_since(network, s),
        }
    });
    NetworkStatus {
        network,
        top: herd
            .and_then(|h| h.top.clone())
            .or(tips.max_by_key(|b| b.height)),
        herd: herd.map_or(HerdState::Off, |h| h.state),
        chain_stalled: i.rules.open.contains(&format!("chain_stalled/{network}")),
        splits: splits.collect(),
        unreachable: ours.clone().any(open),
        perf: (i.perf[index(network)].as_ref()).map(|page| page.summary.clone()),
    }
}

fn node(i: &Inputs, obs: &NodeObs, n: &NodeIn) -> NodeStatus {
    let id = &obs.id;
    let stats = obs.stats.as_ref();
    let recent = i.latest.get(id.as_str());
    let record = i.rules.sync.get(id).filter(|r| !r.synced_before);
    let program = n.status.program.as_ref().unwrap_or(&n.info.program).clone();
    let verified = matches!(program, NodeProgram::Release { .. }).then(|| match n.info.kind {
        NodeKind::Zebrad => "sigstore".to_owned(),
        NodeKind::Zakura => "minisign".to_owned(),
    });
    let day = i.latest.ready.get(id.as_str()).filter(|w| w.secs > 0);
    let peers = sample(obs, i.now).map(|s| {
        // Peers and handshakes are the network's: none from a day row of the network before.
        let day_row = recent.and_then(|r| r.of_chain(r.day));
        // Joined and left, each direction's lifetime counter's rise over the last day.
        let day = recent.and_then(|r| r.now.churn.zip(day_row?.churn));
        let rose = |k: usize| day.and_then(|(now, day)| now[k].checked_sub(day[k]));
        let sum = |a, b| rose(a)?.checked_add(rose(b)?);
        let ht = recent.and_then(|r| r.now.turned_away.zip(day_row?.turned_away));
        let hs = recent.and_then(|r| r.now.handshakes.zip(day_row?.handshakes));
        PeerSetStatus {
            inbound: s.inbound,
            outbound: s.outbound,
            joined_24h: sum(0, 1),
            left_24h: sum(2, 3),
            out_top_group: s.out_top_group,
            reachable: i.rules.reachable.get(id).copied(),
            turned_away_24h: ht.and_then(|(now, day)| {
                let [a, b, c] = [0, 1, 2].map(|k| now[k].checked_sub(day[k]));
                Some([a?, b?, c?])
            }),
            handshake_ms_24h: hs.and_then(|([ms, n], [ms_before, n_before])| {
                ms.checked_sub(ms_before)?
                    .checked_div(n.checked_sub(n_before)?)
            }),
            rtt_ms: s.rtt_ms,
            ping_stalled: s.ping_stalled,
        }
    });
    NodeStatus {
        id: id.clone(),
        name: n.info.name.clone(),
        kind: n.info.kind,
        program: ProgramStatus {
            program,
            verified,
            commit: n.status.commit.clone(),
            sha256: n.status.build.as_ref().map(|b| b.sha256.clone()),
        },
        version: stats
            .map(|s| s.zebrad_version.clone())
            .filter(|v| !v.is_empty()),
        network: obs.network,
        state: state(&obs.phase),
        pruned: n.pruned,
        restarts: obs.restarts,
        // Its run's process lives.
        uptime_secs: (n.status.started_at.filter(|_| n.status.pid.is_some()))
            .map(|at| i.now.saturating_sub(unix_secs(at))),
        height: stats.map(|s| s.height),
        headers: obs.headers,
        behind: stats.map(|s| s.estimated_height.saturating_sub(s.height)),
        peers: stats.map(|s| s.peers),
        ready: stats.and_then(|s| s.ready),
        rpc_error: obs.rpc_problem,
        stalled: i.rules.open.contains(&format!("stalled/{id}")),
        logs: LogStatus {
            warn: n.logs.warn,
            error: n.logs.error,
        },
        now: recent.map(|r| now(r, n.fd_limit)),
        lifetime: recent.map(|r| lifetime(&r.now, n.peak_rss)),
        data_bytes: recent.and_then(|r| r.now.data),
        sync: record.map(|r| sync(r, id.as_str())),
        efficiency: recent.map(|r| efficiency(r, record, day)),
        eos: stats.and_then(|s| s.eos.as_ref()).map(|e| EosStatus {
            block_height: e.block_height,
            estimated_time: unix_secs(e.estimated_time),
        }),
        zeal_requests_per_min: recent
            .and_then(|r| r.rate(r.min10, |r| Some(float(r.zeal_requests))))
            .map(|rate| whole(rate * 60.0)),
        peer_set: peers,
        book: recent
            .and_then(|r| r.now.book)
            .map(|[live, stale, pending, new, failed]| BookStatus {
                live,
                stale,
                pending,
                new,
                failed,
            }),
        day: day.map(|w| DayStatus {
            cpu_pct: w.cpu_secs.map(|cpu| 100.0 * cpu / float(w.secs)),
            hours: float(w.secs) / 3_600.0,
            window: *w,
        }),
    }
}

/// `running`, `failed:port_in_use`: the phase's wire name, with a failure's class.
fn state(phase: &Phase) -> String {
    let wire = serde_json::to_value(phase).unwrap_or_default();
    let name = |key| wire.get(key).and_then(|v| v.as_str());
    match (name("phase"), name("class")) {
        (Some(phase), Some(class)) => format!("{phase}:{class}"),
        (phase, _) => phase.unwrap_or("unknown").to_owned(),
    }
}

fn now(r: &Recent, fd_limit: Option<u32>) -> NowStatus {
    let bps = |f: fn(&Row) -> Option<u64>| r.rate(r.min1, |r| f(r).map(float)).map(whole);
    let disk = |f: fn(&Row) -> u64| r.io_rate(r.min1, f).map(whole);
    // Heights of the node's chain now: not those of the rows before its network changed.
    let blocks = r.rate(r.of_chain(r.min10), |r| r.height.map(f64::from));
    NowStatus {
        cpu_cores: r.cpu_cores(r.min1),
        rss: history::memory(&r.now).map(|row| row.rss),
        read_bps: disk(|r| r.read),
        write_bps: disk(|r| r.written),
        net_in_bps: bps(|r| r.net_in),
        net_out_bps: bps(|r| r.net_out),
        blocks_per_min: blocks.map(|b| b * 60.0),
        fds: r.now.fds,
        fd_limit,
    }
}

fn lifetime(r: &Row, peak_rss: Option<u64>) -> LifetimeStatus {
    LifetimeStatus {
        cpu_secs: r.cpu_secs,
        read: r.read,
        written: r.written,
        net_in: r.net_in,
        net_out: r.net_out,
        up_secs: r.up_secs,
        peak_rss,
    }
}

fn sync(r: &SyncRecord, id: &str) -> SyncStatus {
    let span = r.at_start.zip(r.at_synced);
    // The node's own CPU-seconds, not known, would count as elsewhere.
    let [sibling_cores, elsewhere_cores] = match (span, &r.load_at_start, &r.load_at_synced) {
        (Some((a, b)), Some(start), Some(synced)) if cpu_known(&a, &b) => load(start, synced, id),
        _ => [None; 2],
    };
    SyncStatus {
        first_started_at: r.first_started_at,
        start_height: r.start_height,
        synced_at: r.synced_at,
        wall_secs: r.synced_at.map(|at| at.saturating_sub(r.first_started_at)),
        run_secs: span.and_then(|(a, b)| b.up_secs.checked_sub(a.up_secs)),
        cpu_secs: span
            .filter(|(a, b)| cpu_known(a, b))
            .map(|(a, b)| b.cpu_secs - a.cpu_secs)
            .filter(|c| *c >= 0.0),
        written: (span.filter(|(a, b)| io_known(a, b)))
            .and_then(|(a, b)| b.written.checked_sub(a.written)),
        sibling_cores,
        elsewhere_cores,
    }
}

/// The cores Zeal and the nodes other than `id`, then the rest of the computer, used from `a`
/// to `b` (a sync's first start and SYNCED, or the ends of a compared node's window,
/// `Recorder::compare`), over the seconds the computer's row recorded then, never the node's
/// running time, which a stop shortens. A series missing at `a` counts from 0, as does one
/// whose CPU-seconds fell (its history forgotten: a new series), and one missing at `b` (a
/// node removed) counts as the rest. Each `None` over no second, or when it is negative or
/// not finite.
pub(crate) fn load(a: &LoadAt, b: &LoadAt, id: &str) -> [Option<f64>; 2] {
    let secs = b
        .machine_secs
        .checked_sub(a.machine_secs)
        .filter(|&s| s > 0);
    let before = |name: &str| {
        a.cpu
            .iter()
            .find(|(n, _)| n == name)
            .map_or(0.0, |(_, c)| *c)
    };
    let rise = |(name, cpu): &(String, f64)| {
        let before = before(name);
        if *cpu >= before { cpu - before } else { *cpu }
    };
    let ours: f64 = b.cpu.iter().map(rise).sum();
    let own: f64 = b.cpu.iter().filter(|(name, _)| name == id).map(rise).sum();
    let cores = |cpu: f64| {
        secs.map(|s| cpu / float(s))
            .filter(|c| c.is_finite() && *c >= 0.0)
    };
    [
        cores(ours - own),
        cores(b.machine_cpu - a.machine_cpu - ours),
    ]
}

/// Whether `a` and `b`'s samples both had a CPU figure: the CPU-seconds between them are not
/// known otherwise, as they stood still at a row without one ([`Row::cpu_unknown`]).
fn cpu_known(a: &Row, b: &Row) -> bool {
    !a.cpu_unknown && !b.cpu_unknown
}

/// Whether `a` and `b`'s samples both had I/O counters ([`Row::io_unknown`]).
fn io_known(a: &Row, b: &Row) -> bool {
    !a.io_unknown && !b.io_unknown
}

/// The sync's costs per block, from its first start to its sync or, while it syncs, to now, and
/// at the tip over the ready window `day`, once it spans 100 blocks: never the newest row less
/// the day-old one, which can hold a restart and its catch-up. Neither has a value while its
/// CPU-seconds or its bytes written are not known.
fn efficiency(r: &Recent, record: Option<&SyncRecord>, day: Option<&ReadyWindow>) -> Efficiency {
    let sync = record.and_then(|s| {
        // Synced without counters taken then: no end, as in its sync block.
        let end = match s.synced_at {
            None => r.now,
            Some(_) => s.at_synced?,
        };
        per_block(&s.at_start?, &end, 1_000)
    });
    let data = r.now.data.zip(r.now.height);
    let tip = day.filter(|w| w.blocks >= 100).and_then(|w| {
        Some(PerBlock {
            cpu_secs_per_kblock: 1_000.0 * w.cpu_secs? / float(w.blocks),
            written_per_block: w.written? / w.blocks,
            net_in_per_block: None,
        })
    });
    Efficiency {
        sync,
        tip_24h: tip,
        data_per_block: data.and_then(|(data, height)| data.checked_div(u64::from(height))),
    }
}

/// Costs per block from `a` to `b`, once they span `least` blocks and their CPU-seconds and
/// bytes written are known.
fn per_block(a: &Row, b: &Row, least: u32) -> Option<PerBlock> {
    if !cpu_known(a, b) || !io_known(a, b) {
        return None;
    }
    let blocks = b.height?.checked_sub(a.height?).filter(|&n| n >= least)?;
    let each = |f: fn(&Row) -> Option<u64>| f(b)?.checked_sub(f(a)?)?.checked_div(blocks.into());
    let cpu = b.cpu_secs - a.cpu_secs;
    Some(PerBlock {
        cpu_secs_per_kblock: (cpu >= 0.0).then(|| 1_000.0 * cpu / f64::from(blocks))?,
        written_per_block: each(|r| Some(r.written))?,
        net_in_per_block: each(|r| r.net_in),
    })
}

/// A counter or a time as a float: exact below 2^53, and a rate past that loses nothing shown.
fn float(value: u64) -> f64 {
    value as f64
}

/// A rate rounded to a whole number. The cast saturates, and rates are finite and not negative.
fn whole(rate: f64) -> u64 {
    rate.round() as u64
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        sync::Arc,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use launcher_types::{
        BuildId, EosInfo, ExitClass, ExitInfo, NodeId, NodeStats, RpcProblemKind,
        alerts::AlertKind,
        herd::{BlockRef, HerdState, Split},
    };
    use serde_json::Value;

    use super::*;
    use crate::{
        alerts::{Clock, Observation, Rules, rules::LoadAt},
        peers::PeerSample,
    };

    const T: u64 = 1_765_195_210;
    const SECRET_URL: &str = "https://hooks.example/services/SENTINEL-SECRET";
    const PEER_IP: &str = "198.51.100.9";

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn id(name: &str) -> NodeId {
        NodeId::new(name).expect("test ids are valid slugs")
    }

    fn block(height: u32, hash: &str) -> BlockRef {
        BlockRef {
            height,
            hash: hash.into(),
        }
    }

    /// A row at `t`, at `height`, with `cpu` CPU-seconds and `churn`.
    fn row(t: u64, height: u32, cpu: f64, churn: [u32; 4]) -> Row {
        Row {
            t,
            up: true,
            height: Some(height),
            cpu_secs: cpu,
            rss: 3_100_000_000,
            read: t * 10,
            written: t * 100,
            net_in: Some(t * 1_000),
            net_out: Some(t * 2_000),
            up_secs: t - 1_765_000_000,
            data: Some(268_000_000_000),
            zeal_requests: t / 5,
            churn: Some(churn),
            book: Some([37, 300, 2, 2_900, 1_600]),
            ..Row::default()
        }
    }

    fn info(name: &str, kind: NodeKind, program: NodeProgram) -> NodeInfo {
        NodeInfo {
            id: id(name),
            name: format!("{name} node"),
            kind,
            network: Network::Mainnet,
            data_dir: format!("/srv/{PEER_IP}/{name}"),
            own_folder: None,
            ports: Vec::new(),
            program,
            autostart: true,
            stop_grace_secs: 60,
        }
    }

    fn obs(name: &str, phase: Phase) -> NodeObs {
        NodeObs {
            id: id(name),
            network: Network::Mainnet,
            phase,
            run: 1,
            restarts: 2,
            stats: None,
            headers: None,
            counters: None,
            rpc_problem: None,
            last_exit: None,
            revive_at: None,
            stop_requested: false,
            peers: None,
            v2_peers: false,
        }
    }

    /// Everything [`build`] reads, with a value in every field the document shows and the
    /// sentinels in every free text it is given.
    struct World {
        obs: Vec<NodeObs>,
        ins: Vec<NodeIn>,
        herds: Vec<HerdView>,
        volumes: Vec<VolumeUsage>,
        rules: RuleState,
        latest: Latest,
        alerts: Vec<Alert>,
        perf: PerfPages,
        p2p: Option<P2pCost>,
    }

    impl World {
        fn new() -> Self {
            let release = NodeProgram::Release {
                tag: "v7.3.0".into(),
            };
            let file = NodeProgram::File {
                path: "/opt/zakurad".into(),
            };
            let mut zebrad = obs("zebrad-a", Phase::Running);
            zebrad.stats = Some(NodeStats {
                height: 3_651_198,
                estimated_height: 3_651_200,
                best: Some(block(3_651_198, "00aa")),
                verification_progress: 1.0,
                peers: 38,
                mempool_transactions: 0,
                chain: "main".into(),
                zebrad_version: "7.3.0".into(),
                warning: Some(format!("peer {PEER_IP}:8233 misbehaved")),
                ready: Some(true),
                eos: Some(EosInfo {
                    block_height: 3_700_000,
                    estimated_time: at(1_766_400_000),
                }),
                updated_at: at(T),
            });
            zebrad.headers = Some(3_651_200);
            zebrad.peers = Some(PeerSample {
                serial: 1,
                run: 1,
                at: at(T),
                inbound: 12,
                outbound: 25,
                out_top_group: 3,
                churn: [0; 4],
                stale: false,
                counts: Default::default(),
                rtt_ms: Some([85, 240]),
                ping_stalled: 2,
            });
            let mut zakura = obs(
                "zakura-b",
                Phase::Failed {
                    class: ExitClass::PortInUse,
                },
            );
            zakura.rpc_problem = Some(RpcProblemKind::Refused);
            zakura.last_exit = Some(ExitInfo {
                code: Some(1),
                class: ExitClass::PortInUse,
                detail: Some(format!("address {PEER_IP}:8233 in use")),
                at: at(T - 60),
                requested: false,
                spawned: true,
            });
            let running = Status {
                phase: Phase::Running,
                pid: Some(4_242),
                started_at: Some(at(T - 7_200)),
                run: 1,
                rpc_addr: Some(format!("{PEER_IP}:8232").parse().expect("a socket address")),
                program: Some(release.clone()),
                commit: Some("9dbdddd6".into()),
                build: Some(BuildId {
                    sha256: "ab".repeat(32),
                }),
                ..Status::default()
            };
            let failed = Status {
                phase: zakura.phase.clone(),
                last_exit: zakura.last_exit.clone(),
                started_at: Some(at(T - 600)),
                ..Status::default()
            };
            let split = Split {
                a: vec![id("zebrad-a")],
                b: vec![id("zakura-b")],
                tip_a: block(3_651_198, "00aa"),
                tip_b: block(3_651_150, "00bb"),
                last_common: Some(block(3_651_100, "00cc")),
                first_divergent: (3_651_101, "00dd".into(), "00ee".into()),
                past_rollback: false,
            };
            let mut herd = HerdView::off(Network::Mainnet, at(T));
            (herd.state, herd.top) = (HerdState::Split, Some(block(3_651_200, "00ff")));
            herd.splits = vec![split.clone()];
            // The rules raise the split on its second evaluation, at T - 30.
            let mut rules = Rules::default();
            let seen = Observation {
                splits: vec![(Network::Mainnet, split)],
                ..Observation::default()
            };
            for wall in [T - 60, T - 30] {
                rules.step(&seen, Clock { elapsed: 30, wall });
            }
            let mut state = rules.state;
            // The keys the rules open, the network as its name: `chain_stalled/Mainnet`.
            let stalled = format!("chain_stalled/{}", Network::Mainnet);
            let opened = ["stalled/zakura-b", &stalled, "unreachable/zebrad-a"];
            state.open.extend(opened.map(String::from));
            state.reachable.insert(id("zebrad-a"), false);
            let (start, synced) = (
                row(1_765_000_000, 0, 0.0, [0; 4]),
                row(1_765_052_200, 3_600_000, 48_000.0, [0; 4]),
            );
            state.sync.insert(
                id("zebrad-a"),
                SyncRecord {
                    first_started_at: 1_765_000_000,
                    start_height: Some(0),
                    at_start: Some(start),
                    synced_at: Some(1_765_052_200),
                    synced_height: Some(3_600_000),
                    at_synced: Some(synced),
                    ..SyncRecord::default()
                },
            );
            let mut latest = Latest::default();
            latest.series.insert(
                "zebrad-a".into(),
                Recent {
                    now: Row {
                        turned_away: Some([100, 500, 250]),
                        handshakes: Some([9_000_000, 30_000]),
                        fds: Some(412),
                        ..row(T, 3_651_198, 51_234.0, [210, 230, 105, 100])
                    },
                    min1: Some(row(T - 64, 3_651_197, 51_202.0, [0; 4])),
                    min10: Some(row(T - 640, 3_651_182, 51_000.0, [0; 4])),
                    day: Some(Row {
                        turned_away: Some([4, 20, 10]),
                        handshakes: Some([1_000_000, 10_000]),
                        ..row(T - 86_400, 3_650_000, 41_234.0, [10, 20, 5, 5])
                    }),
                    chain_since: 0,
                },
            );
            latest.series.insert(
                ZEAL.into(),
                Recent {
                    now: Row {
                        t: T,
                        up: true,
                        cpu_secs: 2.0,
                        rss: 41_000_000,
                        written: 640_000,
                        ..Row::default()
                    },
                    min1: Some(Row {
                        t: T - 64,
                        up: true,
                        cpu_secs: 1.75,
                        written: 628_480,
                        ..Row::default()
                    }),
                    min10: None,
                    day: None,
                    chain_since: 0,
                },
            );
            // A day of ready time: 1,152 blocks, 0.041 cores.
            let window = ReadyWindow {
                cpu_secs: Some(3_542.4),
                secs: 86_400,
                rss_peak: 3_400_000_000,
                written: Some(12_000_000_000),
                blocks: 1_152,
                peer_secs: 38 * 86_400,
                net_bytes: 9_000_000_000,
            };
            latest.ready.insert("zebrad-a".into(), window);
            // DESIGN-PERF §7's example, with this world's nodes.
            let perf = serde_json::json!({"measuring": true, "tick_ms": 1000,
                "baseline": "zebrad-a", "seq": 48211, "blocks": 1152, "common_n": 1098,
                "window": [1765108800_u64, 1765195210_u64], "busy_cores_median": 1.4, "stale": 1,
                "split": 0, "dropped": 0, "min_n": 100,
                "nodes": {"zebrad-a": {"seen": 1150, "untimed": 2, "missing": 0,
                    "peers_median": 8.0, "lag": {"n": 1104, "mean_ms": 70.0,
                    "shares": [0.93, 0.07, 0.0, 0.0]},
                    "getblock_ms": {"n": 1150, "mean": 2.1, "median": 1.6, "mode": 1.4,
                        "p95": 4.8, "p99": 8.0},
                    "getblock_fail": {"errors": 0, "timeouts": 0, "skipped": 0},
                    "probes": {"ok": 86390, "errors": 0, "timeouts": 0, "mean_rtt_ms": 0.31}}},
                "comparisons": {"zakura-b": {"lag_diff_ms": {"n": 1104, "mean": 240.0,
                    "lo": 211.0, "hi": 269.0}, "getblock": {"ratio": 1.31, "n": 1150,
                    "saving_ms": 0.5, "saving_n": 1150}}}});
            let page = serde_json::json!({"rev": 1, "summary": perf, "headline": {}, "ids": [],
                "points": [], "by_size": [], "by_tx": [], "latest": []});
            let page = serde_json::from_value(page).expect("the design's example");
            let perf = [Some(Arc::new(page)), None];
            let alert = |n: u64| Alert {
                at: T - 100 + n,
                kind: AlertKind::GaveUp,
                network: Some(Network::Mainnet),
                node: Some(id("zakura-b")),
                text: format!(
                    "GAVE UP zakura-b: port_in_use, {n} automatic restarts since Zeal started"
                ),
                detail: Some(format!("address {PEER_IP}:8233 in use")),
            };
            World {
                obs: vec![zebrad, zakura],
                ins: [
                    (info("zebrad-a", NodeKind::Zebrad, release), running),
                    (info("zakura-b", NodeKind::Zakura, file), failed),
                ]
                .map(|(info, status)| NodeIn {
                    pruned: info.kind == NodeKind::Zakura,
                    info,
                    status,
                    logs: LogCounts {
                        warn: 3,
                        ..LogCounts::new(1)
                    },
                    peak_rss: Some(3_400_000_000),
                    fd_limit: Some(16_384),
                })
                .into(),
                herds: vec![herd],
                volumes: vec![VolumeUsage {
                    label: "/var/lib/zeal".into(),
                    total_bytes: 2_000_000_000_000,
                    free_bytes: 412_000_000_000,
                    nodes: vec![id("zebrad-a"), id("zakura-b")],
                    measured_at: at(T),
                }],
                rules: state,
                latest,
                alerts: (0..60).map(alert).collect(),
                perf,
                // Crawling on for an hour: a few dials, two listener connections.
                p2p: Some(P2pCost {
                    since: T - 3_600,
                    cpu_ms: 2_400,
                    bytes_in: 6_000_000,
                    bytes_out: 900_000,
                    dials: 140,
                    open: 2,
                    asked: 35,
                    paused: false,
                }),
            }
        }

        fn inputs(&self) -> Inputs<'_> {
            Inputs {
                now: T,
                version: "0.2.0",
                mode: Mode::Headless,
                name: "bench-1",
                started_at: T - 7_210,
                webhook: Some(WebhookStatus {
                    pending: 1,
                    oldest_pending_at: Some(T - 30),
                    last_ok_at: Some(T - 600),
                    dropped: 0,
                    url_hash: url_hash(SECRET_URL),
                }),
                nodes: self.obs.iter().zip(&self.ins).collect(),
                herds: &self.herds,
                volumes: &self.volumes,
                rules: &self.rules,
                latest: &self.latest,
                alerts: &self.alerts,
                perf: &self.perf,
                p2p: self.p2p,
            }
        }
    }

    /// Every key in `value`, as a path: an array's items are `[]`, read from its first.
    fn keys(value: &Value, at: &str, out: &mut BTreeSet<String>) {
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    let path = format!("{at}{key}");
                    keys(value, &format!("{path}."), out);
                    out.insert(path);
                }
            }
            Value::Array(items) => {
                if let Some(first) = items.first() {
                    keys(first, &format!("{}[].", at.trim_end_matches('.')), out);
                }
            }
            _ => {}
        }
    }

    /// The field names of work/DESIGN-M3-M6.md §4.5, with DESIGN-PEERS §4.5's `peer_set` and
    /// `book`, runziggurat §3.2's `out_top_group` and `reachable`, DESIGN-PERF §7's `perf`
    /// and `day`, and DESIGN-M6 §2's peer-set figures.
    const SHAPE: &[&str] = &[
        "alerts",
        "alerts[].at",
        "alerts[].kind",
        "alerts[].network",
        "alerts[].node",
        "alerts[].text",
        "networks",
        "networks[].chain_stalled",
        "networks[].herd",
        "networks[].network",
        "networks[].perf",
        "networks[].perf.baseline",
        "networks[].perf.blocks",
        "networks[].perf.busy_cores_median",
        "networks[].perf.common_n",
        "networks[].perf.comparisons",
        "networks[].perf.comparisons.zakura-b",
        "networks[].perf.comparisons.zakura-b.getblock",
        "networks[].perf.comparisons.zakura-b.getblock.n",
        "networks[].perf.comparisons.zakura-b.getblock.ratio",
        "networks[].perf.comparisons.zakura-b.getblock.saving_ms",
        "networks[].perf.comparisons.zakura-b.getblock.saving_n",
        "networks[].perf.comparisons.zakura-b.lag_diff_ms",
        "networks[].perf.comparisons.zakura-b.lag_diff_ms.hi",
        "networks[].perf.comparisons.zakura-b.lag_diff_ms.lo",
        "networks[].perf.comparisons.zakura-b.lag_diff_ms.mean",
        "networks[].perf.comparisons.zakura-b.lag_diff_ms.n",
        "networks[].perf.dropped",
        "networks[].perf.measuring",
        "networks[].perf.min_n",
        "networks[].perf.nodes",
        "networks[].perf.nodes.zebrad-a",
        "networks[].perf.nodes.zebrad-a.getblock_fail",
        "networks[].perf.nodes.zebrad-a.getblock_fail.errors",
        "networks[].perf.nodes.zebrad-a.getblock_fail.skipped",
        "networks[].perf.nodes.zebrad-a.getblock_fail.timeouts",
        "networks[].perf.nodes.zebrad-a.getblock_ms",
        "networks[].perf.nodes.zebrad-a.getblock_ms.mean",
        "networks[].perf.nodes.zebrad-a.getblock_ms.median",
        "networks[].perf.nodes.zebrad-a.getblock_ms.mode",
        "networks[].perf.nodes.zebrad-a.getblock_ms.n",
        "networks[].perf.nodes.zebrad-a.getblock_ms.p95",
        "networks[].perf.nodes.zebrad-a.getblock_ms.p99",
        "networks[].perf.nodes.zebrad-a.lag",
        "networks[].perf.nodes.zebrad-a.lag.mean_ms",
        "networks[].perf.nodes.zebrad-a.lag.n",
        "networks[].perf.nodes.zebrad-a.lag.shares",
        "networks[].perf.nodes.zebrad-a.mines",
        "networks[].perf.nodes.zebrad-a.missing",
        "networks[].perf.nodes.zebrad-a.peers_median",
        "networks[].perf.nodes.zebrad-a.probes",
        "networks[].perf.nodes.zebrad-a.probes.errors",
        "networks[].perf.nodes.zebrad-a.probes.mean_rtt_ms",
        "networks[].perf.nodes.zebrad-a.probes.ok",
        "networks[].perf.nodes.zebrad-a.probes.timeouts",
        "networks[].perf.nodes.zebrad-a.seen",
        "networks[].perf.nodes.zebrad-a.untimed",
        "networks[].perf.seq",
        "networks[].perf.split",
        "networks[].perf.stale",
        "networks[].perf.tick_ms",
        "networks[].perf.window",
        "networks[].splits",
        "networks[].splits[].a",
        "networks[].splits[].b",
        "networks[].splits[].first_divergent",
        "networks[].splits[].first_divergent.a",
        "networks[].splits[].first_divergent.b",
        "networks[].splits[].first_divergent.height",
        "networks[].splits[].last_common",
        "networks[].splits[].last_common.hash",
        "networks[].splits[].last_common.height",
        "networks[].splits[].past_rollback",
        "networks[].splits[].since",
        "networks[].top",
        "networks[].top.hash",
        "networks[].top.height",
        "networks[].unreachable",
        "nodes",
        "nodes[].behind",
        "nodes[].book",
        "nodes[].book.failed",
        "nodes[].book.live",
        "nodes[].book.new",
        "nodes[].book.pending",
        "nodes[].book.stale",
        "nodes[].data_bytes",
        "nodes[].day",
        "nodes[].day.blocks",
        "nodes[].day.cpu_pct",
        "nodes[].day.cpu_secs",
        "nodes[].day.hours",
        "nodes[].day.net_bytes",
        "nodes[].day.peer_secs",
        "nodes[].day.rss_peak",
        "nodes[].day.secs",
        "nodes[].day.written",
        "nodes[].efficiency",
        "nodes[].efficiency.data_per_block",
        "nodes[].efficiency.sync",
        "nodes[].efficiency.sync.cpu_secs_per_kblock",
        "nodes[].efficiency.sync.net_in_per_block",
        "nodes[].efficiency.sync.written_per_block",
        "nodes[].efficiency.tip_24h",
        "nodes[].efficiency.tip_24h.cpu_secs_per_kblock",
        "nodes[].efficiency.tip_24h.net_in_per_block",
        "nodes[].efficiency.tip_24h.written_per_block",
        "nodes[].eos",
        "nodes[].eos.block_height",
        "nodes[].eos.estimated_time",
        "nodes[].headers",
        "nodes[].height",
        "nodes[].id",
        "nodes[].kind",
        "nodes[].lifetime",
        "nodes[].lifetime.cpu_secs",
        "nodes[].lifetime.net_in",
        "nodes[].lifetime.net_out",
        "nodes[].lifetime.peak_rss",
        "nodes[].lifetime.read",
        "nodes[].lifetime.up_secs",
        "nodes[].lifetime.written",
        "nodes[].logs",
        "nodes[].logs.error",
        "nodes[].logs.warn",
        "nodes[].name",
        "nodes[].network",
        "nodes[].now",
        "nodes[].now.blocks_per_min",
        "nodes[].now.cpu_cores",
        "nodes[].now.fd_limit",
        "nodes[].now.fds",
        "nodes[].now.net_in_bps",
        "nodes[].now.net_out_bps",
        "nodes[].now.read_bps",
        "nodes[].now.rss",
        "nodes[].now.write_bps",
        "nodes[].peer_set",
        "nodes[].peer_set.handshake_ms_24h",
        "nodes[].peer_set.in",
        "nodes[].peer_set.joined_24h",
        "nodes[].peer_set.left_24h",
        "nodes[].peer_set.out",
        "nodes[].peer_set.out_top_group",
        "nodes[].peer_set.ping_stalled",
        "nodes[].peer_set.reachable",
        "nodes[].peer_set.rtt_ms",
        "nodes[].peer_set.turned_away_24h",
        "nodes[].peers",
        "nodes[].program",
        "nodes[].program.commit",
        "nodes[].program.from",
        "nodes[].program.sha256",
        "nodes[].program.tag",
        "nodes[].program.verified",
        "nodes[].pruned",
        "nodes[].ready",
        "nodes[].restarts",
        "nodes[].rpc_error",
        "nodes[].stalled",
        "nodes[].state",
        "nodes[].sync",
        "nodes[].sync.cpu_secs",
        "nodes[].sync.elsewhere_cores",
        "nodes[].sync.first_started_at",
        "nodes[].sync.run_secs",
        "nodes[].sync.sibling_cores",
        "nodes[].sync.start_height",
        "nodes[].sync.synced_at",
        "nodes[].sync.wall_secs",
        "nodes[].sync.written",
        "nodes[].uptime_secs",
        "nodes[].version",
        "nodes[].zeal_requests_per_min",
        "updated_at",
        "volumes",
        "volumes[].free",
        "volumes[].mount",
        "volumes[].total",
        "zeal",
        "zeal.cpu_cores",
        "zeal.mode",
        "zeal.name",
        "zeal.p2p",
        "zeal.p2p.asked",
        "zeal.p2p.bytes_in",
        "zeal.p2p.bytes_out",
        "zeal.p2p.cpu_ms",
        "zeal.p2p.dials",
        "zeal.p2p.open",
        "zeal.p2p.paused",
        "zeal.p2p.since",
        "zeal.requests_per_min",
        "zeal.rss",
        "zeal.started_at",
        "zeal.version",
        "zeal.webhook",
        "zeal.webhook.dropped",
        "zeal.webhook.last_ok_at",
        "zeal.webhook.oldest_pending_at",
        "zeal.webhook.pending",
        "zeal.webhook.url_hash",
        "zeal.written_bps",
    ];

    #[test]
    fn the_document_has_the_designed_shape_and_values() {
        let world = World::new();
        let doc = build(&world.inputs());
        let json = serde_json::to_value(&doc).expect("a status document serializes");
        let mut found = BTreeSet::new();
        keys(&json, "", &mut found);
        let shape: BTreeSet<String> = SHAPE.iter().map(|key| key.to_string()).collect();
        assert_eq!(found, shape, "{json:#}");

        // It reads back, as the desktop and the website read it.
        let back: StatusDoc = serde_json::from_value(json.clone()).expect("it reads back");
        assert_eq!(back.nodes[0].program, doc.nodes[0].program);

        let (zebrad, zakura) = (&json["nodes"][0], &json["nodes"][1]);
        assert_eq!(zebrad["state"], "running");
        assert_eq!(zakura["state"], "failed:port_in_use");
        assert_eq!(zebrad["program"]["from"], "release");
        assert_eq!(zebrad["program"]["verified"], "sigstore");
        assert_eq!(zakura["program"]["path"], "/opt/zakurad");
        assert_eq!(zakura["program"]["verified"], Value::Null);
        assert_eq!(zakura["rpc_error"], "refused");
        assert_eq!(zakura["pruned"], true);
        assert_eq!(zakura["now"], Value::Null);
        assert_eq!(
            zakura["uptime_secs"],
            Value::Null,
            "a failed node has no run"
        );
        assert_eq!(zebrad["uptime_secs"], 7_200);
        assert_eq!(zebrad["behind"], 2);
        // Open alerts show as flags.
        assert_eq!(
            (zebrad["stalled"].clone(), zakura["stalled"].clone()),
            (false.into(), true.into())
        );
        let mainnet = &json["networks"][0];
        assert_eq!(
            json["networks"].as_array().map(Vec::len),
            Some(1),
            "no Testnet node"
        );
        assert_eq!(mainnet["herd"], "split");
        assert_eq!(mainnet["chain_stalled"], true);
        assert_eq!(mainnet["unreachable"], true);
        assert_eq!(mainnet["top"]["height"], 3_651_200);
        assert_eq!(
            mainnet["splits"][0]["since"],
            T - 30,
            "raised at the second evaluation"
        );
        assert_eq!(mainnet["splits"][0]["first_divergent"]["b"], "00ee");
        assert_eq!(zebrad["peer_set"]["reachable"], false);
        assert_eq!(
            zebrad["peer_set"]["turned_away_24h"],
            serde_json::json!([96, 480, 240])
        );
        assert_eq!(zebrad["peer_set"]["handshake_ms_24h"], 400);
        assert_eq!(zebrad["peer_set"]["rtt_ms"], serde_json::json!([85, 240]));
        assert_eq!(zebrad["peer_set"]["ping_stalled"], 2);
        assert_eq!(zebrad["book"]["new"], 2_900);
        // Rates over the last minute and 10 minutes, costs from the lifetime counters.
        assert_eq!(zebrad["now"]["cpu_cores"], 0.5);
        assert_eq!(zebrad["now"]["write_bps"], 100);
        assert_eq!(zebrad["now"]["blocks_per_min"], 1.5);
        assert_eq!(
            (
                zebrad["now"]["fds"].clone(),
                zebrad["now"]["fd_limit"].clone()
            ),
            (412.into(), 16_384.into())
        );
        assert_eq!(zebrad["zeal_requests_per_min"], 12);
        assert_eq!(json["zeal"]["requests_per_min"], 12);
        assert_eq!(json["zeal"]["p2p"]["bytes_in"], 6_000_000);
        assert_eq!(json["zeal"]["p2p"]["open"], 2);
        assert_eq!(
            (
                json["zeal"]["cpu_cores"].clone(),
                json["zeal"]["written_bps"].clone()
            ),
            ((0.25 / 64.0).into(), 180.into())
        );
        assert_eq!(zebrad["sync"]["wall_secs"], 52_200);
        assert_eq!(zebrad["sync"]["cpu_secs"], 48_000.0);
        // A row's written bytes are 100 per second of its time.
        let written = 52_200 * 100 / 3_600_000;
        assert_eq!(zebrad["efficiency"]["sync"]["written_per_block"], written);
        // At the tip, costs come from the ready window alone, never from the newest row less
        // the day-old one, which here would span a ready node synced long before it.
        let tip = &zebrad["efficiency"]["tip_24h"];
        assert_eq!(tip["cpu_secs_per_kblock"], 3_075.0);
        assert_eq!(tip["written_per_block"], 12_000_000_000_u64 / 1_152);
        assert_eq!(zebrad["day"]["cpu_pct"], 4.1);
        assert_eq!(zebrad["day"]["hours"], 24.0);
        assert_eq!(zebrad["day"]["rss_peak"], 3_400_000_000_u64);
        assert_eq!(zakura["day"], Value::Null);
        // The figures as the Alerts task summed them; no Testnet node, so no Testnet block.
        assert_eq!(
            mainnet_perf(&json)["comparisons"]["zakura-b"]["getblock"]["saving_ms"],
            0.5
        );
        assert_eq!(
            zebrad["efficiency"]["data_per_block"],
            268_000_000_000 / 3_651_198_u64
        );
        assert_eq!(zebrad["eos"]["estimated_time"], 1_766_400_000);
        // The newest 50 alerts, oldest first.
        let alerts = json["alerts"].as_array().expect("alerts are a list");
        assert_eq!(alerts.len(), MAX_ALERTS);
        assert_eq!(alerts[0]["at"], T - 100 + 10);
    }

    fn mainnet_perf(json: &Value) -> &Value {
        &json["networks"][0]["perf"]
    }

    #[test]
    fn the_syncs_costs_end_at_its_sync_or_while_it_syncs_now() {
        let mut world = World::new();
        let node = |world: &World| build(&world.inputs()).nodes.swap_remove(0);
        let efficiency = |world: &World| node(world).efficiency.expect("a series").sync;
        let record = world.rules.sync.get_mut(&id("zebrad-a")).expect("a record");
        // Synced, with no counters taken at SYNCED: its time at the tip is no sync cost.
        record.at_synced = None;
        let sync = node(&world).sync.expect("a record");
        assert_eq!(
            (sync.run_secs, sync.cpu_secs, sync.written),
            (None, None, None)
        );
        assert_eq!(efficiency(&world), None);
        // Still syncing: from its first start to now.
        let record = world.rules.sync.get_mut(&id("zebrad-a")).expect("a record");
        record.synced_at = None;
        let sync = efficiency(&world).expect("it spans 1,000 blocks");
        assert_eq!(sync.cpu_secs_per_kblock, 1_000.0 * 51_234.0 / 3_651_198.0);
    }

    /// The load beside a sync over synthetic loads: zebrad-a synced over 100,000 s of Zeal's
    /// recording, for 52,200 of which it ran (its rows), with 48,000 CPU-seconds. Zakura used a
    /// core all along, Zeal a quarter, and the rest of the computer half a core.
    #[test]
    fn the_load_beside_a_sync_is_over_the_time_zeal_recorded() {
        let mut world = World::new();
        let at = |secs, machine, cpu: &[(&str, f64)]| LoadAt {
            machine_cpu: machine,
            machine_secs: secs,
            cpu: cpu.iter().map(|&(name, c)| (name.to_owned(), c)).collect(),
        };
        let start = [("zeal", 1_000.0), ("zebrad-a", 0.0), ("zakura-b", 500.0)];
        let synced = [
            ("zeal", 26_000.0),
            ("zebrad-a", 48_000.0),
            ("zakura-b", 100_500.0),
        ];
        let mut load = |start: &[(&str, f64)], synced: &[(&str, f64)], machine: f64| {
            let record = world.rules.sync.get_mut(&id("zebrad-a")).expect("a record");
            record.load_at_start = Some(at(5_000, 10_000.0, start));
            record.load_at_synced = Some(at(105_000, 10_000.0 + machine, synced));
            let sync = build(&world.inputs()).nodes[0].sync.expect("a record");
            assert_eq!(sync.run_secs, Some(52_200), "it ran about half the time");
            (sync.sibling_cores, sync.elsewhere_cores)
        };
        // Over its own 52,200 s it would read 2.39 and 0.96 cores.
        let machine = 48_000.0 + 100_000.0 + 25_000.0 + 50_000.0;
        assert_eq!(load(&start, &synced, machine), (Some(1.25), Some(0.5)));
        // Zakura added during the sync: all its CPU-seconds are the sync's.
        let synced_new = [
            ("zeal", 26_000.0),
            ("zebrad-a", 48_000.0),
            ("zakura-b", 100_000.0),
        ];
        assert_eq!(
            load(&start[..2], &synced_new, machine),
            (Some(1.25), Some(0.5))
        );
        // Zakura removed before SYNCED: what it used counts as the rest of the computer.
        assert_eq!(load(&start, &synced[..2], machine), (Some(0.25), Some(1.5)));
        // A negative figure, as when the computer counted less than the series, is null.
        assert_eq!(load(&start, &synced, 100_000.0), (Some(1.25), None));
        // A counter that fell (a node's data deleted, or the node removed and added again under
        // its id) counts from 0: what it used before counts as elsewhere, as a removed node's
        // does, never as a negative rise that lifts the elsewhere figure by its whole count.
        let earlier = [
            ("zeal", 1_000.0),
            ("zebrad-a", 0.0),
            ("zakura-b", 100_000.0),
        ];
        let again = [
            ("zeal", 26_000.0),
            ("zebrad-a", 48_000.0),
            ("zakura-b", 0.0),
        ];
        assert_eq!(load(&earlier, &again, machine), (Some(0.25), Some(1.5)));
        let again = [
            ("zeal", 26_000.0),
            ("zebrad-a", 48_000.0),
            ("zakura-b", 20_000.0),
        ];
        assert_eq!(load(&earlier, &again, machine), (Some(0.45), Some(1.3)));
        // No recorded second, or no load at either end: null.
        let record = world.rules.sync.get_mut(&id("zebrad-a")).expect("a record");
        record.load_at_synced = Some(at(5_000, 10_000.0 + machine, &synced));
        let sync = |world: &World| build(&world.inputs()).nodes[0].sync.expect("a record");
        assert_eq!(
            (sync(&world).sibling_cores, sync(&world).elsewhere_cores),
            (None, None)
        );
        let record = world.rules.sync.get_mut(&id("zebrad-a")).expect("a record");
        record.load_at_synced = None;
        assert_eq!(
            (sync(&world).sibling_cores, sync(&world).elsewhere_cores),
            (None, None)
        );
        let record = world.rules.sync.get_mut(&id("zebrad-a")).expect("a record");
        (record.load_at_start, record.load_at_synced) = (None, Some(at(105_000, 0.0, &synced)));
        assert_eq!(
            (sync(&world).sibling_cores, sync(&world).elsewhere_cores),
            (None, None)
        );
    }

    /// A node under Rosetta has no CPU figure, and one whose I/O counters the OS refused has no
    /// bytes read or written: those counters stood still, so the rates, the day's CPU and the
    /// costs per block read 0 cores, 0 B/s and 0 CPU-seconds where the charts show gaps (sweep
    /// V15, 48a6af2f). They are null now, and the node's other figures stay. A row taken while
    /// the node was not running measured nothing either.
    #[test]
    fn a_figure_from_a_row_that_did_not_measure_it_is_null() {
        let mut world = World::new();
        let id = id("zebrad-a");
        let recent = world.latest.series.get_mut(id.as_str()).expect("a series");
        let (min1, min10, day) = (&mut recent.min1, &mut recent.min10, &mut recent.day);
        let rows = [
            Some(&mut recent.now),
            min1.as_mut(),
            min10.as_mut(),
            day.as_mut(),
        ];
        for row in rows.into_iter().flatten() {
            (row.cpu_unknown, row.io_unknown, row.memory_unknown) = (true, true, true);
        }
        let window = world.latest.ready.get_mut(id.as_str()).expect("a window");
        (window.cpu_secs, window.written) = (None, None);
        let record = world.rules.sync.get_mut(&id).expect("a record");
        if let Some(synced) = &mut record.at_synced {
            (synced.cpu_unknown, synced.io_unknown) = (true, true);
        }
        // Loads at both ends that, with its CPU known, give 0.09 and 0.81 cores.
        let at = |secs, machine_cpu: f64| LoadAt {
            machine_cpu,
            machine_secs: secs,
            cpu: vec![("zeal".to_owned(), machine_cpu / 10.0)],
        };
        record.load_at_start = Some(at(5_000, 10_000.0));
        record.load_at_synced = Some(at(105_000, 100_000.0));
        let node = build(&world.inputs()).nodes.swap_remove(0);
        let now = node.now.expect("a row");
        assert_eq!(
            (now.cpu_cores, now.read_bps, now.write_bps, now.rss),
            (None, None, None, None)
        );
        assert_eq!(
            (now.net_in_bps, now.blocks_per_min),
            (Some(1_000), Some(1.5))
        );
        let day = node.day.expect("ready time");
        assert_eq!((day.cpu_pct, day.hours), (None, 24.0));
        let efficiency = node.efficiency.expect("a row");
        assert_eq!((efficiency.tip_24h, efficiency.sync), (None, None));
        let sync = node.sync.expect("a record");
        assert_eq!((sync.cpu_secs, sync.written), (None, None));
        assert_eq!(sync.run_secs, Some(52_200));
        // Its own CPU-seconds stood still, so the computer's would read them as elsewhere.
        assert_eq!((sync.sibling_cores, sync.elsewhere_cores), (None, None));

        // Stopped: its newest row measured nothing.
        let recent = world.latest.series.get_mut(id.as_str()).expect("a series");
        recent.now.up = false;
        let now = build(&world.inputs())
            .nodes
            .swap_remove(0)
            .now
            .expect("a row");
        assert_eq!((now.net_in_bps, now.blocks_per_min), (None, None));
    }

    /// A node stopped, moved from Mainnet to Testnet (whose state was synced) and started
    /// again within 10 minutes: its 10-minute row still held Mainnet's height, and blocks a
    /// minute counted from it to Testnet's, hundreds of thousands a minute (bugs-sweep-2 T4).
    /// A row from before the change is another chain's for the heights, and the node's own
    /// for its CPU.
    #[test]
    fn blocks_a_minute_do_not_count_from_another_chains_height() {
        let mut world = World::new();
        let blocks = |world: &World| {
            let node = build(&world.inputs()).nodes.swap_remove(0);
            let now = node.now.expect("a row");
            (now.blocks_per_min, now.cpu_cores)
        };
        let recent = world.latest.series.get_mut("zebrad-a").expect("a series");
        // Testnet's heights, 451,198 below Mainnet's.
        let testnet = |row: &mut Row| row.height = row.height.map(|h| h - 451_198);
        testnet(&mut recent.now);
        if let Some(min1) = &mut recent.min1 {
            testnet(min1);
        }
        // Testnet's first row with a height came 5 minutes ago.
        recent.chain_since = T - 300;
        assert_eq!(blocks(&world), (None, Some(0.5)));
        // On Mainnet all along, the same rows count.
        let recent = world.latest.series.get_mut("zebrad-a").expect("a series");
        if let Some(min10) = &mut recent.min10 {
            testnet(min10);
        }
        recent.chain_since = 0;
        assert_eq!(blocks(&world), (Some(1.5), Some(0.5)));
    }

    #[test]
    fn joined_and_left_in_24h_are_null_when_the_counter_fell_or_a_row_is_missing() {
        let mut world = World::new();
        let peer_set = |world: &World| build(&world.inputs()).nodes[0].peer_set.expect("sampled");
        let counts = |world: &World| (peer_set(world).joined_24h, peer_set(world).left_24h);
        assert_eq!(counts(&world), (Some(410), Some(195)));
        fn recent(world: &mut World) -> &mut Recent {
            world.latest.series.get_mut("zebrad-a").expect("a series")
        }
        // Moved to Testnet 5 minutes ago: the day row counted Mainnet's peers.
        recent(&mut world).chain_since = T - 300;
        assert_eq!(counts(&world), (None, None));
        recent(&mut world).chain_since = 0;
        // The counter fell: a day ago it stood higher than now in one direction.
        if let Some(day) = &mut recent(&mut world).day {
            day.churn = Some([10, 20, 500, 5]);
        }
        assert_eq!(counts(&world), (Some(410), None));
        recent(&mut world).day = None;
        assert_eq!(counts(&world), (None, None));
        recent(&mut world).now.churn = None;
        assert_eq!(counts(&world), (None, None));
        // No sample the rules may read, no peer set.
        if let Some(sample) = &mut world.obs[0].peers {
            sample.stale = true;
        }
        assert_eq!(build(&world.inputs()).nodes[0].peer_set, None);
    }

    /// The failed handshakes are null without a row from a day before, with one from before
    /// the node's network last changed, without them in a row (one stored before them), or
    /// when a counter fell; their mean ms also when no handshake succeeded. The ping times are
    /// the sample's.
    #[test]
    fn turned_away_and_the_handshake_mean_are_null_under_their_rules() {
        let mut world = World::new();
        let peer_set = |world: &World| build(&world.inputs()).nodes[0].peer_set.expect("sampled");
        let both = |world: &World| {
            let set = peer_set(world);
            (set.turned_away_24h, set.handshake_ms_24h)
        };
        assert_eq!(both(&world), (Some([96, 480, 240]), Some(400)));
        assert_eq!(
            (peer_set(&world).rtt_ms, peer_set(&world).ping_stalled),
            (Some([85, 240]), 2)
        );
        // Moved to Testnet 5 minutes ago: the day row counted Mainnet's handshakes.
        let recent = world.latest.series.get_mut("zebrad-a").expect("a series");
        recent.chain_since = T - 300;
        assert_eq!(both(&world), (None, None));
        let recent = world.latest.series.get_mut("zebrad-a").expect("a series");
        recent.chain_since = 0;
        fn day(world: &mut World) -> &mut Row {
            let recent = world.latest.series.get_mut("zebrad-a").expect("a series");
            recent.day.as_mut().expect("a day row")
        }
        // A counter fell: other, then the ms, then the count.
        day(&mut world).turned_away = Some([4, 20, 251]);
        day(&mut world).handshakes = Some([9_000_001, 10_000]);
        assert_eq!(both(&world), (None, None));
        day(&mut world).handshakes = Some([1_000_000, 30_001]);
        assert_eq!(both(&world).1, None);
        // No handshake succeeded in the day, whatever the ms.
        day(&mut world).handshakes = Some([1_000_000, 30_000]);
        assert_eq!(both(&world).1, None);
        // A day row stored before them, then none.
        day(&mut world).turned_away = None;
        day(&mut world).handshakes = None;
        assert_eq!(both(&world), (None, None));
        world
            .latest
            .series
            .get_mut("zebrad-a")
            .expect("a series")
            .day = None;
        assert_eq!(both(&world), (None, None));
        // The sample's ping times, as they are.
        if let Some(sample) = &mut world.obs[0].peers {
            (sample.rtt_ms, sample.ping_stalled) = (None, 0);
        }
        assert_eq!(
            (peer_set(&world).rtt_ms, peer_set(&world).ping_stalled),
            (None, 0)
        );
    }

    #[test]
    fn zeals_requests_are_null_until_a_nodes_rate_is_known() {
        let mut world = World::new();
        let json = |world: &World| serde_json::to_value(build(&world.inputs())).expect("JSON");
        assert_eq!(json(&world)["zeal"]["requests_per_min"], 12);
        // In Zeal's first 10 minutes no node has a row 10 minutes old.
        for recent in world.latest.series.values_mut() {
            recent.min10 = None;
        }
        let doc = json(&world);
        assert_eq!(doc["nodes"][0]["zeal_requests_per_min"], Value::Null);
        assert_eq!(doc["zeal"]["requests_per_min"], Value::Null);
    }

    #[test]
    fn state_is_the_phase_with_a_failures_class() {
        let until = at(T);
        for (phase, state) in [
            (Phase::Running, "running"),
            (Phase::Stopped, "stopped"),
            (Phase::Starting, "starting"),
            (Phase::Backoff { until, crashes: 2 }, "backoff"),
            (
                Phase::Failed {
                    class: ExitClass::PortInUse,
                },
                "failed:port_in_use",
            ),
            (
                Phase::Failed {
                    class: ExitClass::EosHalt,
                },
                "failed:eos_halt",
            ),
        ] {
            assert_eq!(super::state(&phase), state);
        }
    }

    #[test]
    fn the_document_never_carries_a_peer_address_or_the_webhook_url() {
        let world = World::new();
        let text = serde_json::to_string(&build(&world.inputs())).expect("it serializes");
        assert!(!text.contains(PEER_IP), "{text}");
        assert!(!text.contains("SENTINEL"), "{text}");
        assert!(!text.contains("hooks.example"), "{text}");
        let hash = url_hash(SECRET_URL);
        assert!(
            hash.len() == 8 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "{hash}"
        );
        assert!(text.contains(&format!("\"url_hash\":\"{hash}\"")), "{text}");
        // An alert's text says nothing a node wrote; its detail stays out.
        assert!(text.contains("GAVE UP zakura-b"));
        assert!(!text.contains("\"detail\""));
    }
}
