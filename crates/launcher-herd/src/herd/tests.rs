//! The engine's cases as scripted rounds over a simulated chain, with a fake clock: rounds
//! every 5 s. The actor runs one on every tip change and every 10 s.

use std::time::{Duration, SystemTime};

use launcher_types::{
    Level, Network, NodeId, NodeKind, NodeProgram, NodeStats, Phase, STALE_AFTER,
    herd::{BlockRef, BuildTag, ExcludedWhy, HerdState, HerdView, Relation, Side},
};

use super::{Engine, MemberFacts, Now, sim::SimChain};

/// Past NU7 on Mainnet: S is 25 s.
const H: u32 = 3_551_204;

struct Node {
    id: NodeId,
    name: String,
    kind: NodeKind,
    program: NodeProgram,
    /// The build its binary hashes to; `None` until hashed.
    build: Option<BuildTag>,
    phase: Phase,
    /// When its run was spawned: unset unless a test follows its runs.
    started_at: Option<SystemTime>,
    progress: f64,
    /// When its statistics stopped being updated: its RPC hangs.
    stats_at: Option<SystemTime>,
    /// The network zebrad names in `getblockchaininfo`.
    chain: &'static str,
}

struct Harness {
    engine: Engine,
    chain: SimChain,
    nodes: Vec<Node>,
    mono: Duration,
    wall: SystemTime,
}

fn id(index: usize) -> NodeId {
    NodeId::new(match index {
        0 => "zebrad-mainnet".to_owned(),
        n => format!("zebrad-mainnet-{}", n + 1),
    })
    .unwrap()
}

fn name(index: usize) -> String {
    match index {
        0 => "Zebra · Mainnet".to_owned(),
        n => format!("Zebra · Mainnet {}", n + 1),
    }
}

impl Harness {
    /// `count` stable zebrad nodes on the main chain at `height`.
    fn new(network: Network, count: usize, height: u32) -> Self {
        let mut chain = SimChain::new(42);
        let nodes = (0..count)
            .map(|index| {
                chain.put(&id(index), 0, height);
                Node {
                    id: id(index),
                    name: name(index),
                    kind: NodeKind::Zebrad,
                    program: NodeProgram::Bundled,
                    build: Some(bundled_build(&NodeProgram::Bundled)),
                    phase: Phase::Running,
                    started_at: None,
                    progress: 1.0,
                    stats_at: None,
                    chain: match network {
                        Network::Mainnet => "main",
                        Network::Testnet => "test",
                    },
                }
            })
            .collect();
        Harness {
            engine: Engine::new(network),
            chain,
            nodes,
            mono: Duration::from_secs(1_000),
            wall: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
        }
    }

    fn facts(&self) -> Vec<MemberFacts> {
        self.nodes
            .iter()
            .map(|node| {
                let stats = (node.phase == Phase::Running)
                    .then(|| self.chain.position(&node.id))
                    .flatten()
                    .map(|(_, height)| NodeStats {
                        height: u64::from(height),
                        estimated_height: u64::from(height),
                        best: Some(self.chain.tip(&node.id)),
                        verification_progress: node.progress,
                        peers: 8,
                        mempool_transactions: 0,
                        chain: node.chain.into(),
                        zebrad_version: "7.0.0".into(),
                        warning: None,
                        ready: None,
                        eos: None,
                        updated_at: node.stats_at.unwrap_or(self.wall),
                    });
                MemberFacts {
                    id: node.id.clone(),
                    name: node.name.clone(),
                    kind: node.kind,
                    program: node.program.label(node.kind),
                    build: node.build,
                    phase: node.phase.clone(),
                    started_at: node.started_at,
                    stats,
                }
            })
            .collect()
    }

    fn round(&mut self) -> HerdView {
        let facts = self.facts();
        let now = Now {
            mono: self.mono,
            wall: self.wall,
        };
        let chain = &self.chain;
        self.engine.round(facts, now, |probe| chain.answer(probe))
    }

    /// Rounds every 5 s for `secs`, calling `between` before each; the last view.
    fn run_with(&mut self, secs: u64, mut between: impl FnMut(&mut Self, u64)) -> HerdView {
        let mut view = None;
        let mut elapsed = 0;
        while elapsed <= secs {
            between(self, elapsed);
            view = Some(self.round());
            self.mono += Duration::from_secs(5);
            self.wall += Duration::from_secs(5);
            elapsed += 5;
        }
        view.expect("at least one round")
    }

    fn run(&mut self, secs: u64) -> HerdView {
        self.run_with(secs, |_, _| {})
    }

    /// Node `index` runs `program`'s bundled binary.
    fn run_program(&mut self, index: usize, program: NodeProgram) {
        self.nodes[index].build = Some(bundled_build(&program));
        self.nodes[index].program = program;
    }

    fn height(&self, index: usize) -> u32 {
        self.chain.position(&id(index)).expect("placed").1
    }

    /// Moves the nodes in `indices` up one block on their branches.
    fn grow(&mut self, indices: &[usize]) {
        for &index in indices {
            let (branch, height) = self.chain.position(&id(index)).expect("placed");
            self.chain.put(&id(index), branch, height + 1);
        }
    }
}

/// The build of a bundled channel's binary.
fn bundled_build(program: &NodeProgram) -> BuildTag {
    BuildTag(match program {
        NodeProgram::BundledBeta => 0xbe7a_0000_0000_0001,
        NodeProgram::BundledNightly => 0x9e77_0000_0000_0002,
        _ => 0x57ab_0000_0000_0003,
    })
}

/// The label of a bundled zebrad's program, which names its family in a split between builds.
fn zebra(program: NodeProgram) -> String {
    program.label(NodeKind::Zebrad)
}

fn relation(view: &HerdView, index: usize) -> Relation {
    view.node(&id(index)).expect("in the view").relation.clone()
}

#[test]
fn nodes_on_one_chain_agree_after_a_short_probation() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.chain.put(&id(2), 0, H - 1);
    let first = herd.round();
    assert_eq!(first.state, HerdState::Checking, "probation first");
    assert_eq!(first.headline, "Checking your Mainnet nodes…");
    let view = herd.run(10);
    assert_eq!(view.state, HerdState::Agreed);
    assert_eq!(view.level, Level::Healthy);
    assert_eq!(
        view.headline,
        "Your 3 Mainnet nodes agree on block 3,551,204"
    );
    assert_eq!(view.top.as_ref().map(|top| top.height), Some(H));
    assert_eq!(relation(&view, 2), Relation::InAgreement { behind: 1 });
    assert_eq!(view.node(&id(2)).unwrap().word, "1 block behind");
    assert_eq!(view.node(&id(0)).unwrap().word, "agrees");
    assert_eq!(view.spacing_secs, 25);
    assert_eq!(view.branches.len(), 1);
}

#[test]
fn a_node_behind_and_still_advancing_lags() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    // Through probation at the tip first, then falling behind.
    herd.run(10);
    // Blocks arrive every 25 s; the third node gets one in three.
    let view = herd.run_with(250, |herd, elapsed| {
        if elapsed % 25 == 0 {
            herd.grow(&[0, 1]);
        }
        if elapsed % 75 == 0 {
            herd.grow(&[2]);
        }
    });
    let behind = herd.height(0) - herd.height(2);
    assert!(behind > 2);
    assert_eq!(relation(&view, 2), Relation::Lagging { blocks: behind });
    assert_eq!(view.state, HerdState::Degraded);
    assert_eq!(view.level, Level::Attention);
    assert_eq!(
        view.headline,
        format!(
            "2 of your 3 Mainnet nodes agree on block {}; Zebra · Mainnet 3 is {behind} blocks behind",
            launcher_types::thousands(herd.height(0))
        )
    );
}

#[test]
fn a_lagging_node_is_a_problem_only_once_more_than_12_behind_for_12_s() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    let level = |view: &HerdView| view.node(&id(2)).expect("in the view").level;
    // Five blocks behind and keeping pace for 400 s, past 12 S: lagging, attention.
    for _ in 0..5 {
        herd.grow(&[0, 1]);
    }
    let view = herd.run_with(400, |herd, elapsed| {
        if elapsed % 25 == 0 {
            herd.grow(&[0, 1, 2]);
        }
    });
    assert_eq!(view.effective_spacing_secs, 25);
    assert_eq!(relation(&view, 2), Relation::Lagging { blocks: 5 });
    assert_eq!(level(&view), Level::Attention);
    // A quick run of blocks puts it 13 behind, then it hovers around 12: attention, with
    // no flips from round to round.
    for _ in 0..8 {
        herd.grow(&[0, 1]);
    }
    for round in 0..6 {
        if round % 2 == 1 {
            herd.grow(&[2, 2]);
        } else if round > 0 {
            herd.grow(&[0, 0, 1, 1]);
        }
        let view = herd.run(0);
        let blocks = if round % 2 == 1 { 11 } else { 13 };
        assert_eq!(relation(&view, 2), Relation::Lagging { blocks }, "{round}");
        assert_eq!(
            level(&view),
            Level::Attention,
            "{blocks} behind, round {round}"
        );
        assert_eq!(view.level, Level::Attention, "round {round}");
    }
    // More than 12 behind for 12 S in a row: a problem.
    herd.grow(&[0, 0, 1, 1]);
    let view = herd.run_with(295, |herd, elapsed| {
        if elapsed % 25 == 0 && elapsed > 0 {
            herd.grow(&[0, 1, 2]);
        }
    });
    assert_eq!(relation(&view, 2), Relation::Lagging { blocks: 13 });
    assert_eq!(level(&view), Level::Attention, "for 295 s");
    let view = herd.run(0);
    assert_eq!(view.effective_spacing_secs, 25);
    assert_eq!(level(&view), Level::Problem, "for 300 s");
    assert_eq!(view.level, Level::Problem);
    // Back to 11 behind: attention again.
    herd.grow(&[2, 2]);
    let view = herd.run(0);
    assert_eq!(relation(&view, 2), Relation::Lagging { blocks: 11 });
    assert_eq!(level(&view), Level::Attention);
}

#[test]
fn a_node_whose_tip_stops_while_the_others_move_stalls() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    let stuck_at = herd.height(2);
    let view = herd.run_with(150, |herd, elapsed| {
        if elapsed % 25 == 0 {
            herd.grow(&[0, 1]);
        }
    });
    assert_eq!(
        relation(&view, 2),
        Relation::Stalled {
            at: stuck_at,
            replaced_block: false
        }
    );
    assert_eq!(view.state, HerdState::Degraded);
    assert!(
        view.headline
            .ends_with("Zebra · Mainnet 3 is stuck at block 3,551,204"),
        "{}",
        view.headline
    );
    // Stuck for 24 S: a problem.
    let view = herd.run_with(600, |herd, elapsed| {
        if elapsed % 25 == 0 {
            herd.grow(&[0, 1]);
        }
    });
    assert_eq!(view.node(&id(2)).unwrap().level, Level::Problem);
}

#[test]
fn past_probation_a_falling_progress_changes_no_state() {
    // zebrad's progress is its height over one estimated from the clock: it drops for a node
    // that is stuck or behind. 0.9998 is about 700 blocks at this height.
    let low = 0.9998;
    let grow_two = |herd: &mut Harness, elapsed: u64| {
        if elapsed.is_multiple_of(25) {
            herd.grow(&[0, 1]);
        }
    };

    // A stalled node stays stalled, and becomes a problem.
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    let view = herd.run_with(150, grow_two);
    assert!(matches!(relation(&view, 2), Relation::Stalled { .. }));
    herd.nodes[2].progress = low;
    let view = herd.run_with(600, grow_two);
    assert_eq!(
        relation(&view, 2),
        Relation::Stalled {
            at: H,
            replaced_block: false
        }
    );
    assert_eq!(view.node(&id(2)).unwrap().level, Level::Problem);

    // A node behind and still advancing stays lagging.
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    herd.nodes[2].progress = low;
    let view = herd.run_with(250, |herd, elapsed| {
        grow_two(herd, elapsed);
        if elapsed % 75 == 0 {
            herd.grow(&[2]);
        }
    });
    let behind = herd.height(0) - herd.height(2);
    assert_eq!(relation(&view, 2), Relation::Lagging { blocks: behind });
    assert_eq!(view.level, Level::Attention);

    // A herd whose every node stopped stays stalled.
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    herd.run(290);
    for node in &mut herd.nodes {
        node.progress = low;
    }
    let view = herd.run(20);
    assert_eq!(view.state, HerdState::Stalled);
}

#[test]
fn a_node_far_behind_whose_tip_moves_between_rounds_is_catching_up() {
    // The actor runs a round on every tip change and every 10 s: a syncing node's tip changes
    // only when the monitor polls it, so it is unchanged in some rounds.
    let grow_far = |herd: &mut Harness, elapsed: u64| {
        if (elapsed / 5).is_multiple_of(2) {
            let height = herd.height(2);
            herd.chain.put(&id(2), 0, height + 20);
        }
    };

    // Stuck far below the others, then syncing again.
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(30);
    herd.chain.put(&id(0), 0, H + 1_500);
    herd.chain.put(&id(1), 0, H + 1_500);
    let view = herd.run(150);
    assert!(
        matches!(relation(&view, 2), Relation::Stalled { .. }),
        "{:?}",
        relation(&view, 2)
    );
    let view = herd.run_with(120, grow_far);
    assert!(
        matches!(
            relation(&view, 2),
            Relation::CatchingUp {
                same_chain: Some(true),
                ..
            }
        ),
        "{:?}",
        relation(&view, 2)
    );
    assert_eq!(view.node(&id(2)).unwrap().level, Level::Neutral);
    assert_ne!(view.level, Level::Problem);

    // Falling 1,500 blocks behind at once while it syncs.
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(30);
    herd.chain.put(&id(0), 0, H + 1_500);
    herd.chain.put(&id(1), 0, H + 1_500);
    let view = herd.run_with(120, grow_far);
    assert!(
        matches!(relation(&view, 2), Relation::CatchingUp { .. }),
        "{:?}",
        relation(&view, 2)
    );
}

#[test]
fn a_fork_is_found_and_named_with_its_height() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    // The third node follows a branch of its own from H - 2 and keeps growing it.
    let fork_at = H - 2;
    let branch = herd.chain.branch(fork_at);
    herd.chain.put(&id(2), branch, H);
    let view = herd.run_with(30, |herd, elapsed| {
        if elapsed % 10 == 0 {
            herd.grow(&[0, 1, 2]);
        }
    });
    assert_eq!(view.branches.len(), 2);
    assert_eq!(view.branches[1].fork_at, Some(fork_at));
    assert!(!view.branches[1].deep);
    let Relation::Forked { at, side, .. } = relation(&view, 2) else {
        panic!("{:?}", relation(&view, 2));
    };
    assert_eq!((at, side), (fork_at, Side::Minority));
    assert_eq!(view.state, HerdState::Split);
    assert_eq!(view.level, Level::Problem);
    assert_eq!(
        view.headline,
        format!(
            "Zebra · Mainnet 3 is on a different chain since block 3,551,202; your other 2 Mainnet nodes agree on block {}",
            launcher_types::thousands(herd.height(0))
        )
    );
    assert_eq!(relation(&view, 0), Relation::InAgreement { behind: 0 });
}

#[test]
fn a_one_round_blip_changes_nothing() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    let branch = herd.chain.branch(H - 2);
    herd.chain.put(&id(2), branch, H + 1);
    let blip = herd.round();
    assert_eq!(relation(&blip, 2), Relation::InAgreement { behind: 0 });
    assert_eq!(blip.state, HerdState::Agreed);
    herd.chain.put(&id(2), 0, H);
    herd.mono += Duration::from_secs(5);
    herd.wall += Duration::from_secs(5);
    let back = herd.round();
    assert_eq!(back.state, HerdState::Agreed);
}

#[test]
fn a_competing_block_is_a_race_and_settles() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    // Two nodes take X at H + 1, the third Y.
    herd.grow(&[0, 1]);
    let branch = herd.chain.branch(H + 1);
    herd.chain.put(&id(2), branch, H + 1);
    let view = herd.run(15);
    assert_eq!(relation(&view, 2), Relation::Racing { at: H + 1 });
    assert_eq!(view.state, HerdState::Agreed);
    assert_eq!(view.node(&id(2)).unwrap().word, "agrees");
    // The next block settles it: all on a child of X.
    herd.grow(&[0, 1]);
    herd.chain.put(&id(2), 0, H + 2);
    let view = herd.run(10);
    assert_eq!(relation(&view, 2), Relation::InAgreement { behind: 0 });
    assert_eq!(view.branches.len(), 1);
}

#[test]
fn a_node_still_holding_a_replaced_block_is_stuck_on_it() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    let branch = herd.chain.branch(H + 1);
    herd.chain.put(&id(2), branch, H + 1);
    let view = herd.run_with(150, |herd, elapsed| {
        if elapsed % 25 == 0 {
            herd.grow(&[0, 1]);
        }
    });
    assert_eq!(
        relation(&view, 2),
        Relation::Stalled {
            at: H + 1,
            replaced_block: true
        }
    );
    assert!(
        view.node(&id(2))
            .unwrap()
            .word
            .contains("which your other nodes replaced")
    );
}

#[test]
fn a_replaced_block_is_a_stall_also_where_no_side_has_a_majority() {
    // Two zebrads, a zebrad and a Zakura, and two zebrads beside a Zakura: the odd node keeps
    // the block the others replaced. It is stuck on it, and the others are not on a fork.
    for (count, zakura) in [(2, None), (2, Some(1)), (3, Some(2))] {
        let mut herd = Harness::new(Network::Mainnet, count, H);
        if let Some(index) = zakura {
            herd.nodes[index].kind = NodeKind::Zakura;
            herd.nodes[index].name = "Zakura · Mainnet".into();
        }
        herd.run(10);
        let odd = count - 1;
        let others: Vec<usize> = (0..odd).collect();
        let branch = herd.chain.branch(H + 1);
        herd.chain.put(&id(odd), branch, H + 1);
        let view = herd.run_with(150, |herd, elapsed| {
            if elapsed % 25 == 0 {
                herd.grow(&others);
            }
        });
        let case = format!("{count} nodes, Zakura {zakura:?}");
        assert_eq!(
            relation(&view, odd),
            Relation::Stalled {
                at: H + 1,
                replaced_block: true
            },
            "{case}"
        );
        for &index in &others {
            assert_eq!(
                relation(&view, index),
                Relation::InAgreement { behind: 0 },
                "{case}"
            );
        }
        assert_eq!(view.state, HerdState::Degraded, "{case}");
        assert_eq!(view.level, Level::Attention, "{case}");
        assert!(
            view.headline
                .ends_with("is stuck on block 3,551,205, which your other nodes replaced"),
            "{case}: {}",
            view.headline
        );
    }
}

#[test]
fn a_node_in_probation_with_a_competing_block_is_being_checked() {
    // First seen 5 blocks behind, the third node is in its 2-minute probation when it takes
    // the competing block at H + 1.
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.chain.put(&id(2), 0, H - 5);
    herd.run(10);
    herd.chain.put(&id(2), 0, H);
    herd.run(10);
    herd.grow(&[0, 1]);
    let branch = herd.chain.branch(H + 1);
    herd.chain.put(&id(2), branch, H + 1);
    let view = herd.run(30);
    let node = view.node(&id(2)).unwrap();
    assert_eq!(
        node.relation,
        Relation::CatchingUp {
            progress: 1.0,
            same_chain: None
        }
    );
    assert_eq!(node.word, "being checked");
    assert_eq!(node.level, Level::Neutral);
    assert_eq!(view.level, Level::Neutral);
    // A branch of its own, 3 blocks past the fork: another chain while it catches up.
    let branch = herd.chain.branch(H);
    herd.chain.put(&id(2), branch, H + 2);
    let view = herd.run(10);
    let node = view.node(&id(2)).unwrap();
    assert_eq!(
        node.relation,
        Relation::CatchingUp {
            progress: 1.0,
            same_chain: Some(false)
        }
    );
    assert_eq!(node.level, Level::Problem);

    // Testnet races up to 6 blocks: a 4-block one in probation is no other chain either.
    let mut herd = Harness::new(Network::Testnet, 3, 4_471_230);
    herd.chain.put(&id(2), 0, 4_471_225);
    herd.run(10);
    let branch = herd.chain.branch(4_471_229);
    herd.chain.put(&id(2), branch, 4_471_232);
    herd.grow(&[0, 1]);
    let view = herd.run(30);
    let node = view.node(&id(2)).unwrap();
    assert_eq!(
        node.relation,
        Relation::CatchingUp {
            progress: 1.0,
            same_chain: None
        }
    );
    assert_ne!(node.level, Level::Problem);
    assert_ne!(view.level, Level::Problem);
}

#[test]
fn a_restarting_node_counts_and_comes_back() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    herd.nodes[1].phase = Phase::Starting;
    let view = herd.round();
    assert_eq!(
        relation(&view, 1),
        Relation::Excluded {
            why: ExcludedWhy::Restarting
        }
    );
    assert_eq!(view.state, HerdState::Degraded);
    assert_eq!(
        view.headline,
        "2 of your 3 Mainnet nodes agree on block 3,551,204; Zebra · Mainnet 2 is restarting"
    );
    herd.nodes[1].phase = Phase::Running;
    let view = herd.run(15);
    assert_eq!(view.state, HerdState::Agreed);
    // A node stopped by the user is not counted.
    herd.nodes[2].phase = Phase::Stopped;
    let view = herd.round();
    assert_eq!(view.state, HerdState::Agreed);
    assert_eq!(
        view.headline,
        "Your 2 Mainnet nodes agree on block 3,551,204; Zebra · Mainnet 3 is stopped"
    );
    // Every node stopped: nothing is checked.
    for node in &mut herd.nodes {
        node.phase = Phase::Stopped;
    }
    let view = herd.round();
    assert_eq!(view.state, HerdState::Checking);
    assert_eq!(
        view.headline,
        "Not checking: your Mainnet nodes are stopped"
    );
}

#[test]
fn one_node_is_no_herd_and_one_at_the_tip_checks_alone() {
    let mut herd = Harness::new(Network::Mainnet, 1, H);
    let view = herd.run(15);
    assert_eq!(view.state, HerdState::Off);
    assert!(view.headline.is_empty());
    // A second witness catching up: one node checks the chain.
    let mut syncing = Harness::new(Network::Mainnet, 2, H);
    syncing.chain.put(&id(1), 0, 2_000_000);
    syncing.nodes[1].progress = 0.56;
    let view = syncing.run(15);
    assert_eq!(view.state, HerdState::Single);
    assert_eq!(
        relation(&view, 1),
        Relation::CatchingUp {
            progress: 0.56,
            same_chain: Some(true)
        }
    );
    assert_eq!(
        view.headline,
        "One Mainnet node checks the chain, at block 3,551,204; Zebra · Mainnet 2 is catching up (56.0 %)"
    );
    assert_eq!(view.level, Level::Neutral);
    // Both catching up: nothing is through probation.
    syncing.nodes[0].progress = 0.5;
    let mut fresh = Harness::new(Network::Mainnet, 2, 2_000_000);
    fresh.nodes[0].progress = 0.5;
    fresh.nodes[1].progress = 0.5;
    let view = fresh.run(15);
    assert_eq!(view.state, HerdState::Checking);
    assert_eq!(view.headline, "Your Mainnet nodes are catching up");
}

#[test]
fn one_node_at_the_tip_takes_the_level_of_the_other() {
    // The second node syncs again on another chain: a damaged database, or another network.
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    let branch = herd.chain.branch(H - 2_000);
    herd.chain.put(&id(1), branch, H - 1_000);
    herd.nodes[1].progress = 0.7;
    let view = herd.run(15);
    assert_eq!(view.state, HerdState::Single);
    assert_eq!(
        relation(&view, 1),
        Relation::CatchingUp {
            progress: 0.7,
            same_chain: Some(false)
        }
    );
    assert_eq!(view.node(&id(1)).unwrap().level, Level::Problem);
    assert_eq!(view.level, Level::Problem);

    // The second node, at the top, stops answering its probes.
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    herd.run(10);
    herd.grow(&[1]);
    herd.chain.fail(&id(1), true);
    let view = herd.run(45);
    assert_eq!(view.state, HerdState::Single);
    assert_eq!(relation(&view, 1), Relation::Unknown);
    assert_eq!(view.node(&id(1)).unwrap().level, Level::Attention);
    assert_eq!(view.level, Level::Attention);
}

#[test]
fn a_split_between_channels_is_two_implementations_disagreeing() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run_program(2, NodeProgram::BundledBeta);
    herd.run(10);
    let branch = herd.chain.branch(H - 1);
    herd.chain.put(&id(2), branch, H + 1);
    let view = herd.run_with(30, |herd, elapsed| {
        if elapsed % 10 == 0 {
            herd.grow(&[0, 1, 2]);
        }
    });
    assert_eq!(view.state, HerdState::Split);
    let Relation::Forked { side, .. } = relation(&view, 2) else {
        panic!("{:?}", relation(&view, 2));
    };
    assert_eq!(side, Side::Implementations);
    assert!(matches!(
        relation(&view, 0),
        Relation::Forked {
            side: Side::Implementations,
            ..
        }
    ));
    assert_eq!(
        view.headline,
        format!(
            "{} and {} disagree since block 3,551,203",
            zebra(NodeProgram::Bundled),
            zebra(NodeProgram::BundledBeta)
        )
    );
}

#[test]
fn a_split_whose_other_side_stops_still_reads_as_a_sentence() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run_program(2, NodeProgram::BundledBeta);
    herd.run(10);
    let branch = herd.chain.branch(H - 1);
    herd.chain.put(&id(2), branch, H + 1);
    let view = herd.run_with(30, |herd, elapsed| {
        if elapsed % 10 == 0 {
            herd.grow(&[0, 1, 2]);
        }
    });
    assert_eq!(view.state, HerdState::Split);
    // The Beta node stops: the Stable nodes show the split for the debounce, with no other
    // side to name.
    herd.nodes[2].phase = Phase::Stopped;
    let view = herd.run(5);
    assert_eq!(view.state, HerdState::Split);
    assert_eq!(
        view.headline,
        "Your Mainnet nodes disagree since block 3,551,203, and Zeal can't tell which is right"
    );
    let view = herd.run(15);
    assert_eq!(view.state, HerdState::Agreed);
    assert_eq!(
        view.headline,
        format!(
            "Your 2 Mainnet nodes agree on block {}; Zebra · Mainnet 3 is stopped",
            launcher_types::thousands(herd.height(0))
        )
    );
}

#[test]
fn a_split_against_several_implementations_names_both_sides() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.nodes[1].kind = NodeKind::Zakura;
    herd.nodes[1].name = "Zakura · Mainnet".into();
    herd.run_program(2, NodeProgram::BundledBeta);
    herd.run(10);
    let branch = herd.chain.branch(H - 1);
    herd.chain.put(&id(2), branch, H + 1);
    let view = herd.run_with(30, |herd, elapsed| {
        if elapsed % 10 == 0 {
            herd.grow(&[0, 1, 2]);
        }
    });
    assert_eq!(
        view.headline,
        format!(
            "{} and Zakura disagree with {} since block 3,551,203",
            zebra(NodeProgram::Bundled),
            zebra(NodeProgram::BundledBeta)
        )
    );
}

/// A family is a build, not a file name: two nodes on one binary are one family, and a picked
/// file of the same name with other contents is another, named with its build.
#[test]
fn picked_files_of_one_name_are_families_by_their_contents() {
    let split = |builds: [u64; 3]| -> HerdView {
        let mut herd = Harness::new(Network::Mainnet, 3, H);
        for (index, build) in builds.into_iter().enumerate() {
            herd.nodes[index].program = NodeProgram::File {
                path: format!("/home/me/build-{index}/zebrad"),
            };
            herd.nodes[index].build = Some(BuildTag(build));
        }
        herd.run(10);
        let branch = herd.chain.branch(H - 1);
        herd.chain.put(&id(2), branch, H + 1);
        herd.run_with(30, |herd, elapsed| {
            if elapsed % 10 == 0 {
                herd.grow(&[0, 1, 2]);
            }
        })
    };
    let one = split([0x1111_1111_0000_0000; 3]);
    assert!(
        matches!(
            relation(&one, 2),
            Relation::Forked {
                side: Side::Minority,
                ..
            }
        ),
        "one binary, one family: {:?}",
        relation(&one, 2)
    );
    let two = split([
        0x1111_1111_0000_0000,
        0x1111_1111_0000_0000,
        0x2222_2222_0000_0000,
    ]);
    assert!(
        matches!(
            relation(&two, 2),
            Relation::Forked {
                side: Side::Implementations,
                ..
            }
        ),
        "{:?}",
        relation(&two, 2)
    );
    assert_eq!(
        two.headline,
        "zebrad (unverified, picked by you) · build 11111111 and zebrad (unverified, picked by you) · build 22222222 disagree since block 3,551,203"
    );
}

#[test]
fn two_nodes_that_split_cannot_name_the_odd_one() {
    // The same channel: no majority.
    let mut same = Harness::new(Network::Mainnet, 2, H);
    same.run(10);
    let branch = same.chain.branch(H - 2);
    same.chain.put(&id(1), branch, H + 1);
    let view = same.run_with(30, |herd, elapsed| {
        if elapsed % 10 == 0 {
            herd.grow(&[0, 1]);
        }
    });
    assert_eq!(view.state, HerdState::Split);
    assert_eq!(
        view.headline,
        "Your Mainnet nodes disagree since block 3,551,202, and Zeal can't tell which is right"
    );
    // Two channels, one node each: either may be the one cut off.
    let mut mixed = Harness::new(Network::Mainnet, 2, H);
    mixed.run_program(1, NodeProgram::BundledNightly);
    mixed.run(10);
    let branch = mixed.chain.branch(H - 2);
    mixed.chain.put(&id(1), branch, H + 1);
    let view = mixed.run_with(30, |herd, elapsed| {
        if elapsed % 10 == 0 {
            herd.grow(&[0, 1]);
        }
    });
    assert!(
        view.headline.starts_with(
            "Zebra · Mainnet and Zebra · Mainnet 2 disagree since block 3,551,202: one of them"
        ),
        "{}",
        view.headline
    );
}

#[test]
fn a_fork_past_the_rollback_window_is_deep() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    let branch = herd.chain.branch(H - 1_500);
    herd.chain.put(&id(2), branch, H);
    let view = herd.run(20);
    assert!(view.branches[1].deep);
    let Relation::Forked { deep, at, .. } = relation(&view, 2) else {
        panic!("{:?}", relation(&view, 2));
    };
    assert!(deep);
    assert!(at <= H - 1_000);
    assert!(
        view.node(&id(2))
            .unwrap()
            .sentence
            .contains("can't rejoin it by itself")
    );
}

#[test]
fn a_node_whose_own_branch_is_past_the_rollback_window_cannot_rejoin() {
    // The third node's chain split 5 blocks below the others' top, which stopped there, and
    // it went on 1,200 blocks: found exactly, yet past its rollback window.
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    let branch = herd.chain.branch(H - 5);
    herd.chain.put(&id(2), branch, H + 1_200);
    let view = herd.run(20);
    assert_eq!(view.branches[1].fork_at, Some(H - 5));
    assert!(!view.branches[1].deep, "found exactly");
    let Relation::Forked {
        at,
        own,
        side,
        deep,
        ..
    } = relation(&view, 2)
    else {
        panic!("{:?}", relation(&view, 2));
    };
    assert_eq!((at, own, side, deep), (H - 5, 1_206, Side::Minority, true));
    let node = view.node(&id(2)).unwrap();
    assert_eq!(node.word, "on a different chain since block 3,551,199");
    assert_eq!(
        node.sentence,
        "Zebra · Mainnet 3 is on a different chain since block 3,551,199, and can't rejoin it by itself"
    );
    assert_eq!(
        view.headline,
        "Zebra · Mainnet 3 is on a different chain since block 3,551,199, and can't rejoin it by itself; your other 2 Mainnet nodes agree on block 3,551,204"
    );
}

#[test]
fn a_deep_fork_keeps_its_height_as_the_chains_grow() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    let branch = herd.chain.branch(H - 1_500);
    herd.chain.put(&id(2), branch, H);
    let view = herd.run(20);
    assert_eq!(view.branches[1].fork_at, Some(H - 1_000));
    let view = herd.run_with(250, |herd, elapsed| {
        if elapsed % 25 == 0 {
            herd.grow(&[0, 1, 2]);
        }
    });
    assert!(herd.height(2) >= H + 10);
    assert_eq!(view.branches[1].fork_at, Some(H - 1_000));
    assert_eq!(
        view.node(&id(2)).unwrap().word,
        "on a different chain since block 3,550,204 or earlier"
    );
}

#[test]
fn a_deep_fork_names_its_height_as_a_bound() {
    // The last node's chain splits 1,500 blocks back. The search stops 1,000 blocks below the
    // lower top, at block 3,550,204, so the fork is there or earlier.
    let deep = |count: usize, setup: &dyn Fn(&mut Harness)| -> HerdView {
        let mut herd = Harness::new(Network::Mainnet, count, H);
        setup(&mut herd);
        herd.run(10);
        let branch = herd.chain.branch(H - 1_500);
        herd.chain.put(&id(count - 1), branch, H);
        let view = herd.run(20);
        assert_eq!(view.state, HerdState::Split);
        assert!(view.branches[1].deep);
        view
    };
    let word = |view: &HerdView, index: usize| view.node(&id(index)).unwrap().word.clone();

    // A minority.
    let view = deep(3, &|_| {});
    assert_eq!(
        word(&view, 2),
        "on a different chain since block 3,550,204 or earlier"
    );
    assert_eq!(
        view.headline,
        "Zebra · Mainnet 3 is on a different chain since block 3,550,204 or earlier, and can't rejoin it by itself; your other 2 Mainnet nodes agree on block 3,551,204"
    );

    // No majority: two nodes on one channel.
    let view = deep(2, &|_| {});
    for index in 0..2 {
        assert_eq!(
            word(&view, index),
            "disagrees since block 3,550,204 or earlier"
        );
    }
    assert_eq!(
        view.headline,
        "Your Mainnet nodes disagree since block 3,550,204 or earlier, and Zeal can't tell which is right"
    );

    // Two nodes on two channels.
    let view = deep(2, &|herd| herd.run_program(1, NodeProgram::BundledNightly));
    assert!(
        view.headline.starts_with(
            "Zebra · Mainnet and Zebra · Mainnet 2 disagree since block 3,550,204 or earlier: one of them"
        ),
        "{}",
        view.headline
    );

    // Two channels, and two implementations against one channel.
    let view = deep(3, &|herd| herd.run_program(2, NodeProgram::BundledBeta));
    assert_eq!(word(&view, 2), "disagrees since block 3,550,204 or earlier");
    assert_eq!(
        view.headline,
        format!(
            "{} and {} disagree since block 3,550,204 or earlier",
            zebra(NodeProgram::Bundled),
            zebra(NodeProgram::BundledBeta)
        )
    );
    let view = deep(3, &|herd| {
        herd.nodes[1].kind = NodeKind::Zakura;
        herd.nodes[1].name = "Zakura · Mainnet".into();
        herd.run_program(2, NodeProgram::BundledBeta);
    });
    assert_eq!(
        view.headline,
        format!(
            "{} and Zakura disagree with {} since block 3,550,204 or earlier",
            zebra(NodeProgram::Bundled),
            zebra(NodeProgram::BundledBeta)
        )
    );
}

#[test]
fn a_deep_fork_above_a_lower_exact_one_still_reads_as_a_bound() {
    // The third node's chain splits 1,500 blocks back: found only as block 3,550,204 or
    // earlier. The fourth, 600 blocks below the top, splits 1,400 back: found exactly, at
    // block 3,549,804. The lowest height named is the exact one, yet the deep fork may start
    // below it.
    let mut herd = Harness::new(Network::Mainnet, 4, H);
    herd.run(10);
    let deep = herd.chain.branch(H - 1_500);
    herd.chain.put(&id(2), deep, H);
    let shallow = herd.chain.branch(H - 1_400);
    herd.chain.put(&id(3), shallow, H - 600);
    let view = herd.run(20);
    assert_eq!(view.state, HerdState::Split);
    assert_eq!(view.branches.len(), 3);
    assert_eq!(view.branches[1].fork_at, Some(H - 1_000));
    assert!(view.branches[1].deep);
    assert_eq!(view.branches[2].fork_at, Some(H - 1_400));
    assert!(!view.branches[2].deep);
    assert_eq!(
        view.node(&id(3)).unwrap().word,
        "disagrees since block 3,549,804"
    );
    assert_eq!(
        view.headline,
        "Your Mainnet nodes disagree since block 3,549,804 or earlier, and Zeal can't tell which is right"
    );
}

#[test]
fn a_top_that_reorganizes_and_climbs_between_rounds_is_asked_again() {
    // The second node sits 250 blocks below the first, which is asked for its hash there.
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    herd.chain.put(&id(1), 0, H - 250);
    let view = herd.run(200);
    assert_eq!(view.branches.len(), 1);
    // Before the next round the first node reorganizes from H - 500 and climbs 1,500 blocks:
    // its old answer at H - 250 is on the chain it left.
    herd.chain.fork(&id(0), H - 500, H + 1_500);
    let view = herd.round();
    assert_eq!(view.branches.len(), 2);
    assert_eq!(view.branches[1].fork_at, Some(H - 500));
    assert_eq!(
        relation(&view, 1),
        Relation::CatchingUp {
            progress: 1.0,
            same_chain: Some(false)
        }
    );
}

#[test]
fn a_node_whose_chain_changed_while_it_was_stopped_is_asked_again() {
    // The third node sits 2,000 blocks below the others, and the first is asked for its hash
    // there: an answer deep enough to keep.
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.chain.put(&id(2), 0, H - 2_000);
    let view = herd.run(30);
    assert_eq!(view.branches.len(), 1);
    // The user stops the first node and gives it a data folder with a chain that split from
    // the others' 3,000 blocks ago.
    herd.nodes[0].phase = Phase::Stopped;
    herd.run(10);
    herd.chain.fork(&id(0), H - 3_000, H + 5);
    herd.nodes[0].phase = Phase::Running;
    let view = herd.run(10);
    assert_eq!(view.branches.len(), 2);
    assert_eq!(view.branches[0].nodes, [id(1), id(2)]);
    assert_eq!(view.branches[1].nodes, [id(0)]);
}

#[test]
fn a_node_whose_chain_changed_in_a_run_no_round_saw_start_is_asked_again() {
    // As above, but it stops and starts again on the other data folder between two rounds:
    // its start time tells the engine it is another run, whose chain may differ deep down.
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    for node in &mut herd.nodes {
        node.started_at = Some(herd.wall);
    }
    herd.chain.put(&id(2), 0, H - 2_000);
    let view = herd.run(30);
    assert_eq!(view.branches.len(), 1);
    herd.chain.fork(&id(0), H - 3_000, H + 5);
    herd.nodes[0].started_at = Some(herd.wall);
    let view = herd.run(10);
    assert_eq!(view.branches.len(), 2, "{}", view.headline);
    assert_eq!(view.branches[0].nodes, [id(1), id(2)]);
    assert_eq!(view.branches[1].nodes, [id(0)]);
}

#[test]
fn a_node_running_another_network_is_no_witness_of_this_one() {
    // The user set the third node's zebrad.toml to Testnet by hand: its spec keeps it in the
    // Mainnet herd, and it syncs Testnet, about 900,000 blocks above Mainnet.
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.nodes[2].chain = "test";
    herd.chain.fork(&id(2), 1, H + 900_000);
    herd.run(180);
    // A block reaches the first node a round before the second: the herd's top is Mainnet's.
    let view = herd.run_with(0, |herd, _| herd.grow(&[0]));
    assert_eq!(view.top.as_ref().map(|top| top.height), Some(H + 1));
    assert!(!view.headline.contains("can't tell"), "{}", view.headline);
    assert_eq!(
        relation(&view, 2),
        Relation::Excluded {
            why: ExcludedWhy::OtherNetwork
        }
    );
    assert_eq!(view.node(&id(2)).unwrap().word, "on another network");
    assert_eq!(view.state, HerdState::Agreed);
    assert_eq!(
        view.headline,
        "Your 2 Mainnet nodes agree on block 3,551,205; Zebra · Mainnet 3 is on another network"
    );
    // The second node restarts and catches up on the blocks it missed, one a round: it is on
    // the herd's chain, and the first never reads as forked.
    herd.nodes[1].phase = Phase::Starting;
    herd.run(5);
    herd.chain.put(&id(1), 0, H - 3);
    herd.nodes[1].phase = Phase::Running;
    for _ in 0..4 {
        let view = herd.run_with(0, |herd, _| herd.grow(&[1]));
        assert_eq!(view.top.as_ref().map(|top| top.height), Some(H + 1));
        assert!(
            !matches!(
                relation(&view, 1),
                Relation::CatchingUp {
                    same_chain: Some(false),
                    ..
                }
            ),
            "{:?}",
            relation(&view, 1)
        );
        assert!(
            !matches!(relation(&view, 0), Relation::Forked { .. }),
            "{:?}",
            relation(&view, 0)
        );
    }
    // Still syncing the other network, below Mainnet's top: excluded too.
    herd.nodes[2].progress = 0.5;
    herd.chain.put(&id(2), 1, H - 2_000);
    let view = herd.run(10);
    assert_eq!(
        relation(&view, 2),
        Relation::Excluded {
            why: ExcludedWhy::OtherNetwork
        }
    );
    assert_eq!(view.top.as_ref().map(|top| top.height), Some(H + 1));
}

#[test]
fn probes_that_fail_twice_make_a_node_unknown() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.chain.put(&id(2), 0, H - 1);
    herd.run(10);
    // The top nodes take a block, and the first, which the others are placed against, stops
    // answering: the node below cannot be placed, and keeps its state.
    herd.chain.fail(&id(0), true);
    herd.grow(&[0, 1]);
    let view = herd.round();
    assert_eq!(relation(&view, 2), Relation::InAgreement { behind: 1 });
    herd.mono += Duration::from_secs(5);
    herd.wall += Duration::from_secs(5);
    let view = herd.round();
    assert_eq!(relation(&view, 0), Relation::Unknown);
    assert_eq!(view.node(&id(0)).unwrap().word, "not answering");
    // Set aside, it holds up no one: the third node is placed against the second.
    herd.mono += Duration::from_secs(5);
    herd.wall += Duration::from_secs(5);
    let view = herd.round();
    assert_eq!(relation(&view, 2), Relation::InAgreement { behind: 2 });
    assert_eq!(view.state, HerdState::Degraded);
    assert_eq!(
        view.headline,
        "2 of your 3 Mainnet nodes agree on block 3,551,205; Zebra · Mainnet is not answering"
    );
    // Answering again, it is asked again after a while, and is back.
    herd.chain.fail(&id(0), false);
    let view = herd.run(45);
    assert_eq!(view.state, HerdState::Agreed);
}

#[test]
fn a_node_whose_rpc_hangs_is_not_answering_and_the_herd_does_not_agree() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    let view = herd.run(30);
    assert_eq!(view.state, HerdState::Agreed);
    // The third node's RPC hangs: its statistics stop where they were, and it stays Running.
    herd.nodes[2].stats_at = Some(herd.wall);
    herd.chain.fail(&id(2), true);
    let view = herd.run(STALE_AFTER.as_secs() + 15);
    assert_eq!(
        relation(&view, 2),
        Relation::Excluded {
            why: ExcludedWhy::NoStats
        }
    );
    assert_eq!(view.state, HerdState::Degraded);
    assert_ne!(view.level, Level::Healthy);
    assert_eq!(
        view.headline,
        "2 of your 3 Mainnet nodes agree on block 3,551,204; Zebra · Mainnet 3 is not answering its RPC"
    );
    // Every node's RPC hangs: nothing is checked, and the sentence says why.
    for node in &mut herd.nodes {
        node.stats_at.get_or_insert(herd.wall);
    }
    let view = herd.run(120);
    assert_eq!(view.state, HerdState::Checking);
    assert_eq!(
        view.headline,
        "Not checking: your Mainnet nodes are not answering their RPC"
    );
    // One of them is stopped instead.
    herd.nodes[0].phase = Phase::Stopped;
    let view = herd.round();
    assert_eq!(
        view.headline,
        "Not checking: your Mainnet nodes are stopped or not answering their RPC"
    );
}

#[test]
fn a_sudden_genesis_tip_is_unknown_for_the_round() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    herd.chain.put(&id(2), 0, 0);
    let view = herd.round();
    assert_eq!(relation(&view, 2), Relation::Unknown);
    assert_eq!(view.branches.len(), 1, "never placed as a fork");
}

#[test]
fn a_node_started_again_from_an_empty_state_is_catching_up() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    // The user stops the third node and deletes its data: it starts again from genesis.
    herd.nodes[2].phase = Phase::Stopped;
    herd.run(10);
    herd.chain.put(&id(2), 0, 0);
    herd.nodes[2].progress = 0.0;
    herd.nodes[2].phase = Phase::Starting;
    herd.round();
    herd.nodes[2].phase = Phase::Running;
    let view = herd.run(40);
    assert_eq!(
        relation(&view, 2),
        Relation::CatchingUp {
            progress: 0.0,
            same_chain: Some(true)
        }
    );
    let node = view.node(&id(2)).unwrap();
    assert_ne!(node.word, "not answering");
    assert_eq!(node.level, Level::Neutral);
    assert_ne!(view.level, Level::Attention);
}

#[test]
fn testnet_races_up_to_six_blocks() {
    let mut herd = Harness::new(Network::Testnet, 3, 4_471_230);
    herd.run(10);
    let branch = herd.chain.branch(4_471_229);
    herd.chain.put(&id(2), branch, 4_471_233);
    herd.grow(&[0, 1]);
    let view = herd.run(30);
    assert_eq!(relation(&view, 2), Relation::Racing { at: 4_471_229 });
    assert_eq!(view.state, HerdState::Agreed);
}

#[test]
fn the_spacing_follows_nu7() {
    let mut before = Harness::new(Network::Mainnet, 2, 3_500_000);
    let view = before.run(10);
    assert_eq!((view.spacing_secs, view.effective_spacing_secs), (75, 75));
    let mut after = Harness::new(Network::Mainnet, 2, H);
    let view = after.run(10);
    assert_eq!((view.spacing_secs, view.effective_spacing_secs), (25, 25));
}

#[test]
fn the_herd_stalls_after_twelve_spacings_without_a_block_but_not_after_a_wake() {
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    let view = herd.run(290);
    assert_eq!(view.state, HerdState::Agreed);
    let view = herd.run(20);
    assert_eq!(view.state, HerdState::Stalled);
    assert_eq!(view.level, Level::Attention);
    assert!(
        view.headline
            .starts_with("No new block on your Mainnet nodes for"),
        "{}",
        view.headline
    );
    let view = herd.run(300);
    assert_eq!(view.level, Level::Problem);
    // A wake: an hour by the wall clock in one round. The herd gets its grace again.
    herd.wall += Duration::from_secs(3_600);
    let view = herd.round();
    assert_eq!(view.state, HerdState::Agreed);
}

#[test]
fn a_wake_where_the_monotonic_clock_counts_the_sleep_is_a_wake_too() {
    // On Windows the monotonic clock keeps counting through a sleep: two hours on both clocks
    // between two rounds. The first round after it sees the nodes' tips from before.
    let sleep = |herd: &mut Harness| {
        herd.mono += Duration::from_secs(7_200);
        herd.wall += Duration::from_secs(7_200);
    };
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    assert_eq!(herd.run(290).state, HerdState::Agreed);
    sleep(&mut herd);
    let view = herd.round();
    assert_eq!(view.state, HerdState::Agreed, "{}", view.headline);
    assert_eq!(view.level, Level::Healthy);

    // The first round reads the statistics from before the sleep; then both nodes answer on
    // the blocks they had while they reconnect, and the first gets its missed blocks first.
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    assert_eq!(herd.run(290).state, HerdState::Agreed);
    let before = herd.wall;
    sleep(&mut herd);
    for node in &mut herd.nodes {
        node.stats_at = Some(before);
    }
    herd.run(0);
    for node in &mut herd.nodes {
        node.stats_at = None;
    }
    herd.run(15);
    for _ in 0..5 {
        herd.grow(&[0]);
    }
    let view = herd.run(15);
    assert_eq!(relation(&view, 1), Relation::InAgreement { behind: 5 });
    assert_ne!(view.node(&id(1)).unwrap().level, Level::Problem);
    assert_ne!(view.level, Level::Problem, "{}", view.headline);
}

#[test]
fn the_time_every_node_was_stopped_is_not_a_herd_stall() {
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    let view = herd.run_with(400, |herd, elapsed| {
        if elapsed % 25 == 0 {
            herd.grow(&[0, 1]);
        }
    });
    assert_eq!(view.state, HerdState::Agreed);
    // Stop all for 20 min, then Start all: the nodes come back on the tips they had.
    for node in &mut herd.nodes {
        node.phase = Phase::Stopped;
    }
    herd.run(1_200);
    for node in &mut herd.nodes {
        node.phase = Phase::Running;
    }
    let view = herd.run(120);
    assert_eq!(view.state, HerdState::Agreed, "{}", view.headline);
    // The quiet time counts from their return.
    let view = herd.run(200);
    assert_eq!(view.state, HerdState::Stalled);
    assert_eq!(view.level, Level::Attention);
    assert_eq!(
        view.headline,
        "No new block on your Mainnet nodes for 5 min"
    );
}

#[test]
fn a_top_node_back_on_the_block_it_had_brings_no_new_block() {
    // A real herd stall: the second node is one block behind, and no block comes.
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    herd.chain.put(&id(1), 0, H - 1);
    let view = herd.run(320);
    assert_eq!(view.state, HerdState::Stalled);
    // The user restarts the top node: the second keeps watching.
    herd.nodes[0].phase = Phase::Starting;
    let view = herd.run(10);
    assert_eq!(view.state, HerdState::Stalled);
    // It comes back on the block it had: still no new block.
    herd.nodes[0].phase = Phase::Running;
    let view = herd.run(20);
    assert_eq!(view.state, HerdState::Stalled, "{}", view.headline);
    assert_eq!(
        view.headline,
        "No new block on your Mainnet nodes for 6 min"
    );

    // Nor does it bring the blocks between it and a node stuck far below: S_eff keeps what
    // it measured.
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    let view = herd.run_with(1_750, |herd, elapsed| {
        if elapsed % 50 == 0 {
            herd.grow(&[0, 1]);
        }
    });
    assert_eq!(view.effective_spacing_secs, 50);
    let low = herd.height(1) - 150;
    herd.chain.put(&id(1), 0, low);
    herd.run(10);
    herd.nodes[0].phase = Phase::Starting;
    herd.run(10);
    herd.nodes[0].phase = Phase::Running;
    let view = herd.run(10);
    assert_eq!(view.effective_spacing_secs, 50);
}

#[test]
fn blocks_the_herd_catches_up_on_are_not_new_blocks() {
    // Ten rounds in which both nodes sync 29 old blocks each, as after a launch, a wake or
    // Start all.
    fn catch_up(herd: &mut Harness) {
        for _ in 0..10 {
            for _ in 0..29 {
                herd.grow(&[0, 1]);
            }
            herd.round();
            herd.mono += Duration::from_secs(5);
            herd.wall += Duration::from_secs(5);
        }
    }
    // Then new blocks every minute, the first a minute after the catch-up.
    fn blocks_every_minute(herd: &mut Harness, blocks: u64) -> HerdView {
        herd.run_with(55 + (blocks - 1) * 60, |herd, elapsed| {
            if elapsed % 60 == 55 {
                herd.grow(&[0, 1]);
            }
        })
    }

    // A launch while the nodes are behind: S_eff is measured from the new blocks only.
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    catch_up(&mut herd);
    let view = blocks_every_minute(&mut herd, 40);
    assert_eq!(view.effective_spacing_secs, 60);

    // A wake: S_eff keeps what it measured before the sleep...
    herd.wall += Duration::from_secs(7_200);
    catch_up(&mut herd);
    let view = blocks_every_minute(&mut herd, 10);
    assert_eq!(view.effective_spacing_secs, 60);
    // ...so 6 min without a block, not rare at S_eff = 60 s, is no herd stall yet.
    let view = herd.run(360);
    assert_ne!(view.state, HerdState::Stalled, "{}", view.headline);
}

#[test]
fn a_top_node_that_leaves_does_not_stall_a_herd_still_taking_blocks() {
    // The other two nodes are 20 blocks behind and gain one every 2 spacings; the user stops
    // the top node. They still take blocks, so the herd has not stalled.
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    herd.chain.put(&id(1), 0, H - 20);
    herd.chain.put(&id(2), 0, H - 20);
    herd.nodes[0].phase = Phase::Stopped;
    let view = herd.run_with(600, |herd, elapsed| {
        if elapsed % 50 == 0 {
            herd.grow(&[1, 2]);
        }
    });
    assert_ne!(view.state, HerdState::Stalled, "{}", view.headline);
}

#[test]
fn a_node_back_from_a_restart_on_the_block_it_had_is_not_stuck() {
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    herd.run_with(400, |herd, elapsed| {
        if elapsed % 25 == 0 {
            herd.grow(&[0, 1]);
        }
    });
    // Stop all for 20 min, then Start all: the nodes come back on the tips they had.
    for node in &mut herd.nodes {
        node.phase = Phase::Stopped;
    }
    herd.run(1_200);
    for node in &mut herd.nodes {
        node.phase = Phase::Running;
    }
    herd.run(20);
    // The first node syncs 3 blocks before the second: the second is just behind.
    for _ in 0..3 {
        herd.grow(&[0]);
    }
    let view = herd.run(15);
    assert_eq!(relation(&view, 1), Relation::InAgreement { behind: 3 });
    assert_ne!(view.node(&id(1)).unwrap().level, Level::Problem);
}

#[test]
fn a_node_back_from_a_restart_starts_with_no_failed_probes() {
    let step = |herd: &mut Harness| {
        let view = herd.round();
        herd.mono += Duration::from_secs(5);
        herd.wall += Duration::from_secs(5);
        view
    };
    // One failed round before the restart, one after: not two in a row.
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    herd.grow(&[2]);
    herd.chain.fail(&id(2), true);
    step(&mut herd);
    herd.nodes[2].phase = Phase::Starting;
    step(&mut herd);
    herd.nodes[2].phase = Phase::Running;
    let view = step(&mut herd);
    assert_ne!(relation(&view, 2), Relation::Unknown);

    // Set aside just before the restart, and answering after it.
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    herd.grow(&[2]);
    herd.chain.fail(&id(2), true);
    step(&mut herd);
    let view = step(&mut herd);
    assert_eq!(relation(&view, 2), Relation::Unknown);
    herd.nodes[2].phase = Phase::Starting;
    step(&mut herd);
    herd.chain.fail(&id(2), false);
    herd.nodes[2].phase = Phase::Running;
    let view = step(&mut herd);
    assert_ne!(relation(&view, 2), Relation::Unknown);
}

#[test]
fn a_run_whose_start_no_round_saw_starts_afresh() {
    // A node can stop and start again between two rounds: while its network has fewer than
    // two running nodes the actor runs none, and changes within 250 ms make one round. Its
    // start time tells the engine it is another run.
    let step = |herd: &mut Harness| {
        let view = herd.round();
        herd.mono += Duration::from_secs(5);
        herd.wall += Duration::from_secs(5);
        view
    };
    // Through probation at the tip, then back far behind and syncing: catching up at once,
    // not a node at the tip that keeps its old state.
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    for node in &mut herd.nodes {
        node.started_at = Some(herd.wall);
    }
    assert_eq!(herd.run(10).state, HerdState::Agreed);
    herd.chain.put(&id(0), 0, H - 5_000);
    herd.nodes[0].progress = 0.5;
    herd.nodes[0].started_at = Some(herd.wall);
    let view = step(&mut herd);
    assert!(
        matches!(relation(&view, 0), Relation::CatchingUp { .. }),
        "{:?}",
        relation(&view, 0)
    );
    assert_eq!(view.state, HerdState::Single, "{}", view.headline);
    assert_eq!(view.top.as_ref().map(|top| top.height), Some(H));

    // One failed round before such a restart, one after: not two in a row.
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.nodes[2].started_at = Some(herd.wall);
    herd.run(10);
    herd.grow(&[2]);
    herd.chain.fail(&id(2), true);
    step(&mut herd);
    herd.nodes[2].started_at = Some(herd.wall);
    let view = step(&mut herd);
    assert_ne!(relation(&view, 2), Relation::Unknown);
}

#[test]
fn the_nodes_order_does_not_matter() {
    let build = |reverse: bool| {
        let mut herd = Harness::new(Network::Mainnet, 4, H);
        herd.chain.put(&id(3), 0, H - 1);
        let branch = herd.chain.branch(H - 3);
        herd.chain.put(&id(2), branch, H);
        if reverse {
            herd.nodes.reverse();
        }
        herd.run(40)
    };
    let (forward, reversed) = (build(false), build(true));
    assert_eq!(forward.state, reversed.state);
    assert_eq!(forward.headline, reversed.headline);
    for index in 0..4 {
        assert_eq!(relation(&forward, index), relation(&reversed, index));
    }
}

#[test]
fn a_round_asks_at_most_its_budget_and_the_next_round_goes_on() {
    let mut herd = Harness::new(Network::Mainnet, 8, H);
    herd.run(10);
    for index in 1..8 {
        let branch = herd.chain.branch(H - 600 - index as u32 * 50);
        herd.chain.put(&id(index), branch, H);
    }
    let mut asked = 0;
    let facts = herd.facts();
    let now = Now {
        mono: herd.mono,
        wall: herd.wall,
    };
    let chain = &herd.chain;
    let view = herd.engine.round(facts, now, |probe| {
        asked += 1;
        chain.answer(probe)
    });
    assert!(asked <= super::MAX_PROBES, "{asked} probes");
    assert!(view.branches.len() > 1);
    // Later rounds finish the searches from what the first one learned.
    let view = herd.run(60);
    assert_eq!(view.branches.len(), 8);
    assert!(
        view.branches[1..]
            .iter()
            .all(|branch| branch.fork_at.is_some())
    );
}

/// M3 review: each new tip of a node catching up cost the main branch's top node a
/// `getblockhash` in every round, so a synced node beside three syncing ones got about 18 of
/// them a minute on top of Zeal's 10 polls. A catching-up node's check now holds while its tip
/// climbs, for `CATCHING_CHECK_EVERY`, and is made again past it or when its tip falls.
#[test]
fn a_catching_up_nodes_chain_check_asks_the_top_node_once_every_five_minutes() {
    use super::engine::CATCHING_CHECK_EVERY;

    let mut herd = Harness::new(Network::Mainnet, 4, H);
    for index in 1..4 {
        herd.chain.put(&id(index), 0, H - 400_000);
        herd.nodes[index].progress = 0.5;
    }
    // Ten minutes of rounds every 10 s; every syncing node's tip climbs in each, as at each of
    // the monitor's polls.
    let mut asked_top = 0u32;
    let mut round = |herd: &mut Harness| {
        for index in 1..4 {
            let height = herd.height(index);
            herd.chain.put(&id(index), 0, height + 300);
        }
        let facts = herd.facts();
        let now = Now {
            mono: herd.mono,
            wall: herd.wall,
        };
        let chain = &herd.chain;
        let view = herd.engine.round(facts, now, |probe| {
            if probe.node == id(0) {
                asked_top += 1;
            }
            chain.answer(probe)
        });
        herd.mono += Duration::from_secs(10);
        herd.wall += Duration::from_secs(10);
        view
    };
    let mut views = Vec::new();
    for _ in 0..60 {
        views.push(round(&mut herd));
    }
    for (index, view) in views.iter().enumerate().skip(1) {
        for node in 1..4 {
            assert!(
                matches!(
                    relation(view, node),
                    Relation::CatchingUp {
                        same_chain: Some(true),
                        ..
                    }
                ),
                "round {index}, node {node}: {:?}",
                relation(view, node)
            );
        }
    }
    let checks_each = 600 / CATCHING_CHECK_EVERY.as_secs();
    assert!(
        u64::from(asked_top) <= 3 * (checks_each + 1),
        "the top node got {asked_top} getblockhash in 10 minutes"
    );

    // A node whose tip falls (its state replaced) is checked again at once, on another chain.
    let branch = herd.chain.branch(H - 500_000);
    herd.chain.put(&id(1), branch, H - 450_000);
    let before = asked_top;
    let facts = herd.facts();
    let now = Now {
        mono: herd.mono,
        wall: herd.wall,
    };
    let chain = &herd.chain;
    let view = herd.engine.round(facts, now, |probe| {
        if probe.node == id(0) {
            asked_top += 1;
        }
        chain.answer(probe)
    });
    assert!(asked_top > before, "asked again");
    assert!(
        matches!(
            relation(&view, 1),
            Relation::CatchingUp {
                same_chain: Some(false),
                ..
            }
        ),
        "{:?}",
        relation(&view, 1)
    );
}

/// The split check names the last common block and both first-divergent hashes, and searches a
/// fork past the engine's 1,000-block floor down to the block it is at.
#[test]
fn a_split_names_its_last_common_block_and_both_first_divergent_hashes() {
    for depth in [10, 2_500] {
        let mut herd = Harness::new(Network::Mainnet, 3, H);
        herd.run(10);
        let fork_at = H + 1 - depth;
        let branch = herd.chain.fork(&id(2), fork_at, H);
        let view = herd.run(20);
        let [split] = &view.splits[..] else {
            panic!("one split at depth {depth}: {:?}", view.splits);
        };
        assert_eq!(split.a, [id(0), id(1)]);
        assert_eq!(split.b, [id(2)]);
        assert_eq!(
            (&split.tip_a, &split.tip_b),
            (&herd.chain.tip(&id(0)), &herd.chain.tip(&id(2)))
        );
        assert_eq!(
            split.last_common,
            Some(BlockRef {
                height: fork_at - 1,
                hash: herd.chain.hash_on(0, fork_at - 1),
            })
        );
        assert_eq!(
            split.first_divergent,
            (
                fork_at,
                herd.chain.hash_on(0, fork_at),
                herd.chain.hash_on(branch, fork_at)
            )
        );
        assert_eq!(split.past_rollback, depth > 1_000, "depth {depth}");
    }
}

/// A node still syncing on a branch of its own, 2,000 blocks behind the others (the path of
/// seed 24, which the engine only marks as catching up on another chain), is a split; one that
/// syncs on the others' chain is not.
#[test]
fn a_node_syncing_on_a_branch_of_its_own_is_a_split() {
    for own in [false, true] {
        let mut herd = Harness::new(Network::Mainnet, 3, H);
        herd.nodes[2].progress = 0.5;
        let branch = match own {
            true => herd.chain.fork(&id(2), H - 2_500, H - 2_000),
            false => 0,
        };
        herd.chain.put(&id(2), branch, H - 2_000);
        // Its tip climbs at each round; the check holds it at one tip for five minutes.
        let view = herd.run_with(30, |herd, _| {
            herd.chain.put(&id(2), branch, herd.height(2) + 10);
        });
        assert!(matches!(
            relation(&view, 2),
            Relation::CatchingUp { same_chain: Some(same), .. } if same != own
        ));
        if !own {
            assert!(view.splits.is_empty(), "{:?}", view.splits);
            continue;
        }
        let [split] = &view.splits[..] else {
            panic!("one split: {:?}", view.splits);
        };
        assert_eq!(
            (&split.a[..], &split.b[..]),
            (&[id(0), id(1)][..], &[id(2)][..])
        );
        assert_eq!(split.first_divergent.0, H - 2_500);
        assert_eq!(
            split.last_common.as_ref().map(|block| block.height),
            Some(H - 2_501)
        );
        // Its own branch is shorter than the rollback window: it can still switch.
        assert!(!split.past_rollback);
    }
}

/// A node behind on the others' chain shares their branch, and two chains that part within
/// the 3 blocks below the lower top race: neither is a split. 4 blocks below is one.
#[test]
fn a_node_lagging_on_the_same_chain_or_racing_is_no_split() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.chain.put(&id(2), 0, H - 50);
    assert!(herd.run(20).splits.is_empty());
    for (fork_at, split) in [(H, false), (H - 2, false), (H - 3, true)] {
        let mut herd = Harness::new(Network::Mainnet, 3, H);
        herd.run(10);
        herd.chain.fork(&id(2), fork_at, H);
        let view = herd.run(10);
        assert_eq!(
            view.splits.len(),
            usize::from(split),
            "a fork at H - {}",
            H - fork_at
        );
    }
    // Chains apart from genesis on have no common block.
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    herd.chain.fork(&id(1), 0, H);
    let view = herd.run(20);
    let [split] = &view.splits[..] else {
        panic!("one split: {:?}", view.splits);
    };
    assert_eq!(
        (split.last_common.as_ref(), split.first_divergent.0),
        (None, 0)
    );
    assert!(split.past_rollback);
}

/// The split check's probes of a node syncing on a branch of its own: its first search down to
/// genesis takes two rounds, then, while its tip climbs, ten minutes cost the top node one look
/// every five minutes, the one the engine's own check of the syncing node asks, and the syncing
/// node none.
#[test]
fn a_split_with_a_syncing_node_costs_a_probe_every_five_minutes() {
    use std::collections::BTreeMap;

    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.nodes[2].progress = 0.5;
    let branch = herd.chain.fork(&id(2), H - 500_000, H - 400_000);
    let mut asked: BTreeMap<NodeId, u32> = BTreeMap::new();
    for round in 0..62 {
        herd.chain.put(&id(2), branch, herd.height(2) + 300);
        let facts = herd.facts();
        let now = Now {
            mono: herd.mono,
            wall: herd.wall,
        };
        let chain = &herd.chain;
        let view = herd.engine.round(facts, now, |probe| {
            if round > 1 {
                *asked.entry(probe.node.clone()).or_default() += 1;
            }
            chain.answer(probe)
        });
        assert_eq!(view.splits.len(), usize::from(round > 0), "round {round}");
        herd.mono += Duration::from_secs(10);
        herd.wall += Duration::from_secs(10);
    }
    assert_eq!(asked, BTreeMap::from([(id(0), 2)]));
}

/// Two chains apart from genesis on, both climbing in every round: once their split is known,
/// its search costs nothing more (the genesis blocks stay known), and a round asks only the
/// agreement's own few probes.
#[test]
fn chains_apart_from_genesis_cost_no_search_once_known() {
    let mut herd = Harness::new(Network::Mainnet, 2, H);
    herd.chain.fork(&id(1), 0, H - 10);
    assert_eq!(herd.run(10).splits.len(), 1);
    for round in 0..30 {
        herd.grow(&[0, 1]);
        let facts = herd.facts();
        let now = Now {
            mono: herd.mono,
            wall: herd.wall,
        };
        let chain = &herd.chain;
        let mut asked = 0;
        let view = herd.engine.round(facts, now, |probe| {
            asked += 1;
            chain.answer(probe)
        });
        let [split] = &view.splits[..] else {
            panic!("round {round}: one split: {:?}", view.splits);
        };
        assert_eq!(
            (split.last_common.as_ref(), split.first_divergent.0),
            (None, 0)
        );
        assert!(asked <= 4, "round {round}: {asked} probes");
        herd.mono += Duration::from_secs(5);
        herd.wall += Duration::from_secs(5);
    }
}

/// A node catching up within 1,000 blocks of a top that takes a block in every round, stuck
/// there or climbing slowly: the split check holds its placement with its tip, so on the top's
/// chain the top node answers only the engine's own look every five minutes, as it would
/// without the split check, and the others nothing. On a branch of its own, 100 blocks down,
/// its split's hint is held too: each new hold asks the top node again at the fork, and the
/// node itself too once its tip moved.
#[test]
fn a_catching_node_near_a_moving_top_costs_the_split_check_nothing() {
    use std::collections::BTreeMap;

    for (own, climbs) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut herd = Harness::new(Network::Mainnet, 3, H);
        herd.nodes[2].progress = 0.5;
        let branch = match own {
            true => herd.chain.fork(&id(2), H - 600, H - 500),
            false => 0,
        };
        herd.chain.put(&id(2), branch, H - 500);
        let mut asked: BTreeMap<NodeId, u32> = BTreeMap::new();
        for round in 0..62 {
            herd.grow(&[0, 1]);
            if climbs && round % 3 == 0 {
                herd.grow(&[2]);
            }
            let facts = herd.facts();
            let now = Now {
                mono: herd.mono,
                wall: herd.wall,
            };
            let chain = &herd.chain;
            let view = herd.engine.round(facts, now, |probe| {
                if round > 1 {
                    *asked.entry(probe.node.clone()).or_default() += 1;
                }
                chain.answer(probe)
            });
            assert_eq!(view.splits.len(), usize::from(own), "round {round}");
            assert!(
                matches!(
                    relation(&view, 2),
                    Relation::CatchingUp { same_chain: Some(same), .. } if same != own
                ),
                "round {round}"
            );
            herd.mono += Duration::from_secs(10);
            herd.wall += Duration::from_secs(10);
        }
        // The engine's own checks of node 2, at five and ten minutes; on a branch, both
        // hashes at the fork at each new hold.
        let expected = match (own, climbs) {
            (false, _) => BTreeMap::from([(id(0), 2)]),
            (true, false) => BTreeMap::from([(id(0), 2 + 2 * 2)]),
            (true, true) => BTreeMap::from([(id(0), 2 + 2 * 2), (id(2), 2 * 2)]),
        };
        assert_eq!(asked, expected, "own: {own}, climbs: {climbs}");
    }
}

/// A known split stays in the view while its check can't finish: in rounds where a probe it
/// needs fails, while its minority node is set aside after two of them, and in the round it is
/// back. A finished check that finds the chains joined drops it.
#[test]
fn a_split_stays_while_its_check_cannot_finish() {
    let mut herd = Harness::new(Network::Mainnet, 3, H);
    herd.run(10);
    herd.chain.fork(&id(2), H - 9, H);
    // Both sides keep mining, so the answers near the fork are asked again in every round.
    let mine = |herd: &mut Harness, _: u64| herd.grow(&[0, 1, 2]);
    let view = herd.run_with(20, mine);
    let [known] = &view.splits[..] else {
        panic!("one split: {:?}", view.splits);
    };
    let known = known.clone();
    let same = |view: &HerdView| {
        matches!(
            &view.splits[..],
            [split] if split.a == known.a
                && split.b == known.b
                && split.first_divergent.0 == known.first_divergent.0
        )
    };
    herd.chain.fail(&id(2), true);
    // Two rounds with failed probes, then 30 s aside.
    for round in 0..10 {
        let view = herd.run_with(0, mine);
        if round == 3 {
            assert_eq!(relation(&view, 2), Relation::Unknown, "set aside");
        }
        assert!(same(&view), "round {round}: {:?}", view.splits);
    }
    herd.chain.fail(&id(2), false);
    for round in 0..10 {
        let view = herd.run_with(0, mine);
        assert!(same(&view), "back, round {round}: {:?}", view.splits);
    }
    // Joined: node 2 is back on the others' chain.
    let top = herd.height(0);
    herd.chain.put(&id(2), 0, top);
    let view = herd.run(10);
    assert!(view.splits.is_empty(), "{:?}", view.splits);
    // A node that stops leaves the split at once. One restarting after a crash is only not
    // checked, unless fewer than two nodes then run: the herd shows none, and nothing carries
    // past it.
    let backoff = Phase::Backoff {
        until: SystemTime::UNIX_EPOCH,
        crashes: 1,
    };
    for (count, phase, kept) in [
        (3, Phase::Stopped, false),
        (3, backoff.clone(), true),
        (2, backoff, false),
    ] {
        let mut herd = Harness::new(Network::Mainnet, count, H);
        herd.run(10);
        let last = count - 1;
        herd.chain.fork(&id(last), H - 9, H);
        let mine = |herd: &mut Harness, _: u64| herd.grow(&(0..count).collect::<Vec<_>>());
        assert_eq!(herd.run_with(20, mine).splits.len(), 1);
        herd.nodes[last].phase = phase.clone();
        let view = herd.run_with(0, mine);
        assert_eq!(
            view.splits.len(),
            usize::from(kept),
            "{count} nodes, {phase:?}"
        );
    }
}
