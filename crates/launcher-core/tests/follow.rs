//! Follow mode (docs/HEADLESS.md, "Follow mode"): the plan over random release lists through
//! `window`, the nodes and folders it never touches, low disk, a release unavailable after two
//! days of failures, follow mode off, and passes applied to a registry of fake-zebrad nodes, where
//! a superseded followed node goes with its data and one the config file names stays. Linux only,
//! as releases are.

#![cfg(target_os = "linux")]

#[path = "support/helpers.rs"]
mod support;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use launcher_core::{
    clock,
    follow::{self, Disk, FollowConfig, FollowState, Plan, UNAVAILABLE_AFTER},
    nodes::{NodeLayout, NodeSpec},
    paths::Paths,
    recorder::{Latest, Recent},
    registry::{self, RegistryConfig, RegistryHandle},
    releases::{self, GhRelease},
    settings::{SettingsHandle, SettingsStore},
};
use launcher_types::{
    Network, NodeId, NodeKind, NodeProgram, NodeUpdate, Phase, ReleaseInfo, ReleaseState,
    alerts::{Alert, AlertKind},
    history::Row,
    status::Mode,
};
use support::{fake_zebrad, within};

const DAY: u64 = 86_400;
const NOW: u64 = 1_800_000_000;
const GB: u64 = 1_000_000_000;

fn config(kinds: &[NodeKind]) -> FollowConfig {
    FollowConfig {
        kinds: kinds.to_vec(),
        network: Network::Mainnet,
        prune: true,
        min_free_gb: BTreeMap::from([(NodeKind::Zebrad, 350), (NodeKind::Zakura, 40)]),
    }
}

/// A release of `kind` in the window, or not, in `state`.
fn release(kind: NodeKind, tag: &str, in_window: bool, state: ReleaseState) -> ReleaseInfo {
    ReleaseInfo {
        kind,
        tag: tag.into(),
        published_at: NOW - DAY,
        in_window,
        retired: false,
        state,
    }
}

fn listed(tag: &str) -> ReleaseInfo {
    release(NodeKind::Zebrad, tag, true, ReleaseState::Listed)
}

fn id(id: &str) -> NodeId {
    NodeId::new(id).expect("a valid id")
}

/// A node of `kind` on `network` running `tag`, made by follow mode or not.
fn node(name: &str, kind: NodeKind, network: Network, tag: &str, followed: bool) -> NodeSpec {
    NodeSpec {
        id: id(name),
        name: name.into(),
        kind,
        network,
        program: NodeProgram::Release { tag: tag.into() },
        layout: NodeLayout::Folder,
        followed,
        ..NodeSpec::first(network)
    }
}

fn texts(alerts: &[Alert]) -> Vec<&str> {
    alerts.iter().map(|alert| alert.text.as_str()).collect()
}

fn ids(nodes: &[NodeSpec]) -> Vec<&str> {
    nodes.iter().map(|node| node.id.as_str()).collect()
}

/// SplitMix64 (Steele, Lea and Flood 2014): seeded, so a failure replays.
struct SplitMix64(u64);

impl SplitMix64 {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }
}

/// The numbers of a `vX.Y.Z` tag, written independently of the product's.
fn semver(tag: &str) -> Option<(u64, u64, u64)> {
    let parts: Vec<u64> = (tag.strip_prefix('v')?.split('.'))
        .map(|part| {
            part.parse()
                .ok()
                .filter(|_| part.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect::<Option<_>>()?;
    match parts[..] {
        [a, b, c] => Some((a, b, c)),
        _ => None,
    }
}

/// Over random release lists, each kind's window from `window` as the releases task publishes
/// it: the nodes follow mode makes are never of a draft, a prerelease or a retired tag (on
/// Mainnet, a tag no newer than one retired), at most `keep` of a kind, the newest by semver of
/// the window less the retired ones, so an older release never takes a retired one's place,
/// and each is a followed release node that starts at launch, pruned only for Zakura.
#[test]
fn followed_nodes_are_the_newest_stable_releases_of_the_window() {
    let mut rng = SplitMix64(0x5EED_F011);
    for _ in 0..1_000 {
        let keep = usize::try_from(rng.below(4)).expect("below 4");
        let mut infos = Vec::new();
        let mut eligible: BTreeMap<NodeKind, BTreeSet<(u64, u64, u64)>> = BTreeMap::new();
        for kind in NodeKind::ALL {
            let rels: Vec<(GhRelease, u64)> = (0..rng.below(10))
                .map(|_| {
                    let (a, b, c) = (rng.below(3), rng.below(4), rng.below(3));
                    let tag_name = match rng.below(5) {
                        0 => format!("v{a}.{b}.{c}-rc.{}", rng.below(3)),
                        1 => format!("{a}.{b}.{c}"),
                        _ => format!("v{a}.{b}.{c}"),
                    };
                    let days = rng.below(200);
                    let at = UNIX_EPOCH + Duration::from_secs(NOW - days * DAY);
                    let release = GhRelease {
                        tag_name,
                        draft: rng.below(5) == 0,
                        prerelease: rng.below(5) == 0,
                        published_at: Some(clock::rfc3339(at)),
                        assets: Vec::new(),
                    };
                    (release, days)
                })
                .collect();
            let retired: BTreeSet<String> = (rels.iter())
                .filter(|_| rng.below(6) == 0)
                .map(|(release, _)| release.tag_name.clone())
                .collect();
            let list: Vec<GhRelease> = rels.iter().map(|(release, _)| release.clone()).collect();
            let window = releases::window(&list, NOW, keep, releases::MAX_AGE_DAYS);
            let newest_retired = retired.iter().filter_map(|tag| semver(tag)).max();
            let is_retired = |tag: &String| {
                retired.contains(tag)
                    || semver(tag).zip(newest_retired).is_some_and(|(v, n)| v <= n)
            };
            let mut stable = BTreeSet::new();
            let mut tags = BTreeSet::new();
            for (r, days) in &rels {
                let tag = &r.tag_name;
                if !r.draft && !r.prerelease && *days <= 120 {
                    stable.extend(semver(tag).map(|v| (v, !is_retired(tag))));
                }
                // The releases task publishes each tag once.
                if tags.insert(tag) {
                    let in_window = window.contains(tag);
                    let mut info = release(kind, tag, in_window, ReleaseState::Listed);
                    info.retired = releases::is_retired(tag, &retired);
                    infos.push(info);
                }
            }
            let newest = (stable.iter().rev()).take(keep);
            let kept = newest.filter(|(_, runs)| *runs).map(|(v, _)| *v);
            eligible.entry(kind).or_default().extend(kept);
        }
        let mut state = FollowState::default();
        let plan = follow::plan(
            &config(&NodeKind::ALL),
            &mut state,
            &infos,
            &[],
            &free(u64::MAX),
            NOW,
        );
        assert!(plan.remove.is_empty() && plan.alerts.is_empty(), "{plan:?}");
        for kind in NodeKind::ALL {
            let made: Vec<&NodeSpec> = plan.add.iter().filter(|n| n.kind == kind).collect();
            let versions: Vec<_> = (made.iter())
                .map(|node| match &node.program {
                    NodeProgram::Release { tag } => {
                        let want = format!("{}-{}-mainnet", kind.slug(), tag.replace('.', "-"));
                        assert_eq!(node.id.as_str(), want);
                        semver(tag).expect("a vX.Y.Z tag")
                    }
                    other => panic!("{other:?}"),
                })
                .collect();
            let newest = eligible.get(&kind).into_iter().flatten().rev();
            assert_eq!(versions, newest.copied().collect::<Vec<_>>(), "{infos:?}");
            for node in made {
                assert!(
                    node.followed && node.autostart && !node.from_file,
                    "{node:?}"
                );
                assert_eq!(node.prune, kind == NodeKind::Zakura, "{node:?}");
                assert_eq!(node.network, Network::Mainnet);
            }
        }
    }
}

/// A node follow mode did not make is never removed nor taken over, even of the kind, network and
/// release it follows, or with the id it would give; a node it made on another network is left
/// as it is.
#[test]
fn a_node_follow_mode_did_not_make_is_never_touched() {
    let (zebrad, mainnet) = (NodeKind::Zebrad, Network::Mainnet);
    let nodes = [
        node("mine", zebrad, mainnet, "v7.2.0", false),
        node("zebrad-v7-4-0-mainnet", zebrad, mainnet, "v7.4.0", false),
        node(
            "zebrad-v7-1-0-testnet",
            zebrad,
            Network::Testnet,
            "v7.1.0",
            true,
        ),
    ];
    let releases = [
        listed("v7.4.0"),
        listed("v7.3.0"),
        release(zebrad, "v7.2.0", false, ReleaseState::Listed),
    ];
    let mut state = FollowState::default();
    let plan = follow::plan(
        &config(&[zebrad]),
        &mut state,
        &releases,
        &nodes,
        &free(u64::MAX),
        NOW,
    );
    assert!(plan.remove.is_empty(), "{plan:?}");
    assert_eq!(ids(&plan.add), ["zebrad-v7-3-0-mainnet"]);
}

/// Low disk: a new node needs its kind's free space, beyond what the followed nodes, the ones made
/// in the same pass too, have yet to take of theirs; else none is made and VERSIONS says so once,
/// and it is made once there is room.
#[test]
fn low_disk_starts_nothing_and_raises_versions_once() {
    let config = config(&[NodeKind::Zebrad]);
    let releases = [listed("v7.4.0"), listed("v7.3.0")];
    let mut state = FollowState::default();
    let low = follow::plan(&config, &mut state, &releases, &[], &free(349 * GB), NOW);
    assert!(low.add.is_empty() && low.remove.is_empty(), "{low:?}");
    assert_eq!(
        texts(&low.alerts),
        [
            "VERSIONS zebrad v7.4.0 on mainnet not started: low disk, 349 GB free, 350 GB needed",
            "VERSIONS zebrad v7.3.0 on mainnet not started: low disk, 349 GB free, 350 GB needed",
        ]
    );
    assert!(
        low.alerts
            .iter()
            .all(|a| a.kind == AlertKind::Versions && a.node.is_none())
    );
    let again = follow::plan(
        &config,
        &mut state,
        &releases,
        &[],
        &free(349 * GB),
        NOW + 60,
    );
    assert_eq!(again, Plan::default(), "told once");
    // Zeal starts again from follow.json, the disk still low: still told once.
    let saved = serde_json::to_vec(&state).expect("the state serializes");
    let mut state: FollowState = serde_json::from_slice(&saved).expect("follow.json reads");
    let restarted = follow::plan(
        &config,
        &mut state,
        &releases,
        &[],
        &free(349 * GB),
        NOW + 90,
    );
    assert_eq!(restarted, Plan::default(), "told once across a restart");
    // Room for one: the newest is made, and the other still waits, untold again.
    let one = follow::plan(
        &config,
        &mut state,
        &releases,
        &[],
        &free(500 * GB),
        NOW + 120,
    );
    assert_eq!(ids(&one.add), ["zebrad-v7-4-0-mainnet"]);
    assert!(one.alerts.is_empty(), "{one:?}");
    // A minute later the new node's folder is still empty, and the free space the same: the
    // space it has yet to take is held back, so the other still waits.
    let next = follow::plan(
        &config,
        &mut state,
        &releases,
        &one.add,
        &free(500 * GB),
        NOW + 180,
    );
    assert_eq!(next, Plan::default());
    // Once its folder holds 300 GB, it holds back only the 50 GB it may still grow by.
    let grown = Disk {
        sizes: BTreeMap::from([(one.add[0].id.clone(), 300 * GB)]),
        ..free(500 * GB)
    };
    let two = follow::plan(&config, &mut state, &releases, &one.add, &grown, NOW + 240);
    assert_eq!(ids(&two.add), ["zebrad-v7-3-0-mainnet"]);
}

/// [`Disk::read`] lists every folder in `<data>/nodes` and reads its volume; the sizes are the
/// Recorder's.
#[test]
fn the_disk_lists_every_folder_in_nodes() {
    let dir = tempfile::tempdir().expect("a temporary folder");
    let paths = Paths::under(dir.path());
    let (zebrad, mainnet) = (NodeKind::Zebrad, Network::Mainnet);
    let nodes = [
        node("zebrad-v7-4-0-mainnet", zebrad, mainnet, "v7.4.0", true),
        node("mine", zebrad, mainnet, "v7.4.0", false),
    ];
    for node in &nodes {
        fs::create_dir_all(paths.node_folder(&node.id).data_dir()).expect("a state folder");
    }
    let disk = Disk::read(&paths.nodes_dir()).expect("the disk reads");
    assert!(disk.free > 0 && disk.sizes.is_empty(), "{disk:?}");
    let folders: Vec<&str> = disk.folders.iter().map(String::as_str).collect();
    assert_eq!(folders, ["mine", "zebrad-v7-4-0-mainnet"]);
}

/// [`follow::followed_sizes`] gives the sizes the Recorder last took of the followed nodes only:
/// a node the config file names is left out, and so is a followed node not yet sized.
#[test]
fn the_sizes_are_the_followed_nodes_last_sizes() {
    let (zebrad, mainnet) = (NodeKind::Zebrad, Network::Mainnet);
    let nodes = [
        node("zebrad-v7-4-0-mainnet", zebrad, mainnet, "v7.4.0", true),
        node("zebrad-v7-3-0-mainnet", zebrad, mainnet, "v7.3.0", true),
        node("zebrad-v7-2-0-mainnet", zebrad, mainnet, "v7.2.0", true),
        node("mine", zebrad, mainnet, "v7.4.0", false),
    ];
    let recent = |data| Recent {
        now: Row {
            data,
            ..Row::default()
        },
        min1: None,
        min10: None,
        day: None,
        chain_since: 0,
    };
    let latest = Latest {
        series: BTreeMap::from([
            ("zebrad-v7-4-0-mainnet".into(), recent(Some(300 * GB))),
            ("zebrad-v7-3-0-mainnet".into(), recent(None)),
            ("mine".into(), recent(Some(200 * GB))),
        ]),
        ..Latest::default()
    };
    let sizes = follow::followed_sizes(&nodes, &latest);
    assert_eq!(
        sizes,
        BTreeMap::from([(id("zebrad-v7-4-0-mainnet"), 300 * GB)])
    );
}

/// R1 review: a Mainnet halt at v7.3.0's end of support retired v7.3.0 on every network, so a
/// Testnet follower removed its v7.3.0 node with its data, and the Mainnet window refilled with
/// v7.1.0, past its own end of support. Now a retired release goes on Mainnet only, and nothing
/// older takes its place.
#[test]
fn a_retired_release_goes_on_mainnet_only_and_is_not_replaced() {
    let (zebrad, testnet) = (NodeKind::Zebrad, Network::Testnet);
    let retired = |tag: &str| ReleaseInfo {
        retired: true,
        ..listed(tag)
    };
    // The window of 2 keeps v7.3.0, and v7.1.0 is listed outside it.
    let releases = [
        retired("v7.3.0"),
        retired("v7.2.0"),
        ReleaseInfo {
            in_window: false,
            ..retired("v7.1.0")
        },
    ];
    let mainnet = [node(
        "zebrad-v7-3-0-mainnet",
        zebrad,
        Network::Mainnet,
        "v7.3.0",
        true,
    )];
    let mut state = FollowState::default();
    let on_mainnet = follow::plan(
        &config(&[zebrad]),
        &mut state,
        &releases,
        &mainnet,
        &free(u64::MAX),
        NOW,
    );
    assert_eq!(ids(&on_mainnet.remove), ["zebrad-v7-3-0-mainnet"]);
    assert!(on_mainnet.add.is_empty(), "{on_mainnet:?}");

    let on_testnet = [
        node("zebrad-v7-3-0-testnet", zebrad, testnet, "v7.3.0", true),
        node("zebrad-v7-2-0-testnet", zebrad, testnet, "v7.2.0", true),
    ];
    let config = FollowConfig {
        network: testnet,
        ..config(&[zebrad])
    };
    let mut state = FollowState::default();
    let plan = follow::plan(
        &config,
        &mut state,
        &releases,
        &on_testnet,
        &free(u64::MAX),
        NOW,
    );
    assert_eq!(plan, Plan::default());
}

/// A release of the window whose download or verification has failed for 2 days is unavailable:
/// VERSIONS says so once, its followed node goes and none is made for it, what follow mode
/// remembers survives a restart, and a verified program makes it available again.
#[test]
fn a_release_failing_for_two_days_is_unavailable() {
    let config = config(&[NodeKind::Zebrad]);
    let failed = ReleaseState::Failed {
        why: "connection refused".into(),
        retry_at: None,
    };
    let rejected = ReleaseState::Rejected {
        why: "bad signature".into(),
    };
    let releases = [
        release(NodeKind::Zebrad, "v7.4.0", true, failed),
        listed("v7.3.0"),
    ];
    let mut state = FollowState::default();
    let first = follow::plan(&config, &mut state, &releases, &[], &free(u64::MAX), NOW);
    assert_eq!(
        ids(&first.add),
        ["zebrad-v7-4-0-mainnet", "zebrad-v7-3-0-mainnet"],
        "a node is made while its download is tried again"
    );
    let nodes = first.add;
    // Another failure, a rejection, does not restart the count.
    let releases = [
        release(NodeKind::Zebrad, "v7.4.0", true, rejected),
        listed("v7.3.0"),
    ];
    let before = NOW + UNAVAILABLE_AFTER - 1;
    let waits = follow::plan(
        &config,
        &mut state,
        &releases,
        &nodes,
        &free(u64::MAX),
        before,
    );
    assert_eq!(waits, Plan::default());

    let json = serde_json::to_vec(&state).expect("it serializes");
    let mut state: FollowState = serde_json::from_slice(&json).expect("it reads back");
    let after = NOW + UNAVAILABLE_AFTER;
    let gone = follow::plan(
        &config,
        &mut state,
        &releases,
        &nodes,
        &free(u64::MAX),
        after,
    );
    assert_eq!(ids(&gone.remove), ["zebrad-v7-4-0-mainnet"]);
    assert!(gone.add.is_empty(), "{gone:?}");
    assert_eq!(
        texts(&gone.alerts),
        [
            "VERSIONS zebrad v7.4.0 on mainnet unavailable: its download or verification failed for 2 days"
        ]
    );
    let left = &nodes[1..];
    let quiet = follow::plan(
        &config,
        &mut state,
        &releases,
        left,
        &free(u64::MAX),
        after + 60,
    );
    assert_eq!(quiet, Plan::default(), "told once, and never made again");

    let verified = ReleaseState::Verified {
        sha256: "00".into(),
        commit: None,
    };
    let releases = [
        release(NodeKind::Zebrad, "v7.4.0", true, verified),
        listed("v7.3.0"),
    ];
    let back = follow::plan(
        &config,
        &mut state,
        &releases,
        left,
        &free(u64::MAX),
        after + 120,
    );
    assert_eq!(ids(&back.add), ["zebrad-v7-4-0-mainnet"]);
}

/// follow = [] (the default) changes nothing and remembers nothing, whatever the window, the
/// followed nodes and the disk; nor does a kind whose window is empty, as before its list was
/// ever fetched.
#[test]
fn follow_off_changes_nothing() {
    let (zebrad, mainnet) = (NodeKind::Zebrad, Network::Mainnet);
    let nodes = [node(
        "zebrad-v7-1-0-mainnet",
        zebrad,
        mainnet,
        "v7.1.0",
        true,
    )];
    let failed = ReleaseState::Failed {
        why: "timeout".into(),
        retry_at: None,
    };
    let releases = [listed("v7.4.0"), release(zebrad, "v7.3.0", true, failed)];
    let mut state = FollowState::default();
    for now in [NOW, NOW + 3 * UNAVAILABLE_AFTER] {
        let plan = follow::plan(&config(&[]), &mut state, &releases, &nodes, &free(0), now);
        assert_eq!(plan, Plan::default());
    }
    assert_eq!(state, FollowState::default());
    let unknown = [release(zebrad, "v7.4.0", false, ReleaseState::Listed)];
    let plan = follow::plan(
        &config(&[zebrad]),
        &mut state,
        &unknown,
        &nodes,
        &free(0),
        NOW,
    );
    assert_eq!(plan, Plan::default());
}

/// A pass applied to a registry of fake-zebrad nodes: the followed node of a release that left
/// the window is stopped and removed with its data, a node someone added of the same kind,
/// network and release stays, and the new release's node is added and started, each change a
/// VERSIONS alert.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_superseded_followed_node_is_removed_with_its_data() {
    let dir = tempfile::tempdir().expect("a temporary folder");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("dirs");
    // Headless's: no first node, and the first run done.
    let settings = SettingsStore::open_in(&paths, None, Mode::Headless).expect("settings");
    let mut nodes = RegistryConfig::new(paths.clone(), fake_zebrad());
    nodes.keep_one = false;
    nodes.customize = Some(Arc::new(|_, supervisor| {
        supervisor.stop_grace = Duration::from_secs(3);
    }));
    let registry = registry::spawn(nodes, settings.clone()).expect("the registry starts");
    let (zebrad, mainnet) = (NodeKind::Zebrad, Network::Mainnet);
    let old = node("zebrad-v7-2-0-mainnet", zebrad, mainnet, "v7.2.0", true);
    let mine = node("mine", zebrad, mainnet, "v7.2.0", false);
    for spec in [old.clone(), mine.clone()] {
        let spec = NodeSpec {
            ports: Vec::new(),
            ..spec
        };
        within(registry.add_spec(spec)).await.expect("added");
    }
    let chain = paths.node_folder(&old.id).data_dir().join("state/chain");
    fs::create_dir_all(chain.parent().expect("a parent")).expect("a state folder");
    fs::write(&chain, "blocks").expect("a chain");
    let kept = paths.node_folder(&mine.id).data_dir().to_path_buf();

    let releases = [
        listed("v7.3.0"),
        release(zebrad, "v7.2.0", false, ReleaseState::Listed),
    ];
    let specs: Vec<NodeSpec> = registry.nodes().iter().map(|n| n.spec()).collect();
    let mut state = FollowState::default();
    let follow = config_free(&[zebrad]);
    let plan = follow::plan(&follow, &mut state, &releases, &specs, &free(u64::MAX), NOW);
    assert_eq!(ids(&plan.remove), ["zebrad-v7-2-0-mainnet"]);
    let alerts = within(follow::apply(&registry, &settings.current(), plan, NOW)).await;
    assert_eq!(
        texts(&alerts),
        [
            "VERSIONS zebrad-v7-2-0-mainnet removed with its data: zebrad v7.2.0 is no longer followed",
            "VERSIONS zebrad-v7-3-0-mainnet added and started: zebrad v7.3.0 is new in the window",
        ]
    );
    assert!(
        !paths.node_folder(&old.id).data_dir().exists(),
        "its data went"
    );
    assert!(kept.exists(), "the node someone added keeps its folder");
    let left: Vec<NodeSpec> = registry.nodes().iter().map(|n| n.spec()).collect();
    assert_eq!(ids(&left), ["mine", "zebrad-v7-3-0-mainnet"]);
    assert!(left[1].followed && left[1].autostart && left[1].ports.len() == 4);
    // Started: without the releases task its release is no verified program, so the spawn
    // fails, after the start was asked for.
    let new = registry.node(&left[1].id).expect("the new node");
    within(async {
        while new.supervisor.status().phase == Phase::Stopped {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    within(registry.shutdown()).await;
}

/// A disk with `bytes` free, no followed node's folder measured and no folder left.
fn free(bytes: u64) -> Disk {
    Disk {
        free: bytes,
        ..Disk::default()
    }
}

/// [`config`] with no free space needed.
fn config_free(kinds: &[NodeKind]) -> FollowConfig {
    FollowConfig {
        min_free_gb: BTreeMap::new(),
        ..config(kinds)
    }
}

/// A headless registry of fake-zebrad nodes in `dir`, with no node yet.
fn headless_registry(dir: &std::path::Path) -> (Paths, SettingsHandle, RegistryHandle) {
    let paths = Paths::under(dir);
    paths.ensure_dirs().expect("dirs");
    let settings = SettingsStore::open_in(&paths, None, Mode::Headless).expect("settings");
    let mut nodes = RegistryConfig::new(paths.clone(), fake_zebrad());
    nodes.keep_one = false;
    let registry = registry::spawn(nodes, settings.clone()).expect("the registry starts");
    (paths, settings, registry)
}

/// A followed node the config file names ([`NodeUpdate::from_file`], as a reload does) is
/// follow mode's no more, and saved so: a pass whose window left its release, or with a picked
/// program, removes nothing, and the removals with their data planned before are refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_followed_node_the_file_names_is_never_removed() {
    let dir = tempfile::tempdir().expect("a temporary folder");
    let (paths, settings, registry) = headless_registry(dir.path());
    let (zebrad, mainnet) = (NodeKind::Zebrad, Network::Mainnet);
    let old = node("zebrad-v7-2-0-mainnet", zebrad, mainnet, "v7.2.0", true);
    let path = fake_zebrad().display().to_string();
    let picked = NodeSpec {
        program: NodeProgram::File { path },
        ..node("zebrad-v7-1-0-mainnet", zebrad, mainnet, "v7.1.0", true)
    };
    for spec in [&old, &picked] {
        let spec = NodeSpec {
            ports: Vec::new(),
            ..spec.clone()
        };
        within(registry.add_spec(spec)).await.expect("added");
    }
    let chain = paths.node_folder(&old.id).data_dir().join("state/chain");
    fs::create_dir_all(chain.parent().expect("a parent")).expect("a state folder");
    fs::write(&chain, "blocks").expect("a chain");
    let left = release(zebrad, "v7.2.0", false, ReleaseState::Listed);
    let (follow, releases) = (config_free(&[zebrad]), [listed("v7.3.0"), left]);
    let specs = || -> Vec<NodeSpec> { registry.nodes().iter().map(|n| n.spec()).collect() };
    let mut state = FollowState::default();
    let before = follow::plan(
        &follow,
        &mut state,
        &releases,
        &specs(),
        &free(u64::MAX),
        NOW,
    );
    assert_eq!(ids(&before.remove), [old.id.as_str(), picked.id.as_str()]);

    for spec in [&old, &picked] {
        let claim = NodeUpdate {
            from_file: true,
            ..NodeUpdate::default()
        };
        within(registry.update(&spec.id, claim))
            .await
            .expect("the file's");
    }
    let saved = settings.nodes();
    assert!(
        saved.iter().all(|n| n.from_file && !n.followed),
        "{saved:?}"
    );
    let after = follow::plan(
        &follow,
        &mut state,
        &releases,
        &specs(),
        &free(u64::MAX),
        NOW + 60,
    );
    assert!(after.remove.is_empty(), "{after:?}");
    let before = Plan {
        add: Vec::new(),
        ..before
    };
    let alerts = within(follow::apply(
        &registry,
        &settings.current(),
        before,
        NOW + 60,
    ))
    .await;
    assert!(alerts.is_empty(), "{alerts:?}");
    assert_eq!(ids(&specs()), [old.id.as_str(), picked.id.as_str()]);
    assert_eq!(fs::read(&chain).expect("the chain stays"), b"blocks");
    within(registry.shutdown()).await;
}

/// A folder left in `<data>/nodes` with the id follow mode would give (a node the file dropped
/// keeps its chain there) is never taken: no node is made with that id, the folder stays as it
/// is, and VERSIONS says so once; once the folder is gone, the node is made.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_left_in_nodes_is_never_taken() {
    let dir = tempfile::tempdir().expect("a temporary folder");
    let (paths, settings, registry) = headless_registry(dir.path());
    let left = id("zebrad-v7-3-0-mainnet");
    let chain = paths.node_folder(&left).data_dir().join("state/chain");
    fs::create_dir_all(chain.parent().expect("a parent")).expect("a state folder");
    fs::write(&chain, "blocks").expect("a chain");

    let (follow, releases) = (config_free(&[NodeKind::Zebrad]), [listed("v7.3.0")]);
    let mut state = FollowState::default();
    let disk = Disk::read(&paths.nodes_dir()).expect("the disk reads");
    let plan = follow::plan(&follow, &mut state, &releases, &[], &disk, NOW);
    let alerts = within(follow::apply(&registry, &settings.current(), plan, NOW)).await;
    assert!(registry.node(&left).is_err(), "{alerts:?}");
    assert_eq!(fs::read(&chain).expect("the chain stays"), b"blocks");
    assert_eq!(
        texts(&alerts),
        [
            "VERSIONS zebrad v7.3.0 on mainnet not started: nodes/zebrad-v7-3-0-mainnet holds a folder follow mode did not make"
        ]
    );
    let again = follow::plan(&follow, &mut state, &releases, &[], &disk, NOW + 60);
    assert_eq!(again, Plan::default(), "told once");

    fs::remove_dir_all(paths.node_folder(&left).data_dir()).expect("the folder goes");
    let disk = Disk::read(&paths.nodes_dir()).expect("the disk reads");
    let made = follow::plan(&follow, &mut state, &releases, &[], &disk, NOW + 120);
    assert_eq!(ids(&made.add), [left.as_str()]);
    within(registry.shutdown()).await;
}

/// A node follow mode adds that cannot be saved leaves no folder behind, which would keep its
/// release from ever running: the next pass makes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_followed_node_that_cannot_be_saved_leaves_no_folder() {
    let dir = tempfile::tempdir().expect("a temporary folder");
    let (paths, settings, registry) = headless_registry(dir.path());
    // launcher.json cannot be replaced while a folder holds its name.
    let file = paths.settings_file();
    let _ = fs::remove_file(&file);
    fs::create_dir_all(file.join("held")).expect("a folder in launcher.json's place");
    let made = id("zebrad-v7-3-0-mainnet");
    let (follow, releases) = (config_free(&[NodeKind::Zebrad]), [listed("v7.3.0")]);
    let mut state = FollowState::default();
    let disk = Disk::read(&paths.nodes_dir()).expect("the disk reads");
    let plan = follow::plan(&follow, &mut state, &releases, &[], &disk, NOW);
    let alerts = within(follow::apply(&registry, &settings.current(), plan, NOW)).await;
    assert!(registry.node(&made).is_err(), "{alerts:?}");
    let folder = paths.node_folder(&made).data_dir().to_path_buf();
    assert!(!folder.exists(), "{alerts:?}");

    fs::remove_dir_all(&file).expect("the folder goes");
    let disk = Disk::read(&paths.nodes_dir()).expect("the disk reads");
    let again = follow::plan(&follow, &mut state, &releases, &[], &disk, NOW + 60);
    assert_eq!(ids(&again.add), [made.as_str()]);
    within(registry.shutdown()).await;
}
