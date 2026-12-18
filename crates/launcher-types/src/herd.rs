//! The herd's agreement on the wire (docs/HERD.md): for each network, whether the nodes Zeal
//! runs are on one chain, which of them are behind, stuck or on another branch, and the
//! sentence the overview shows. `launcher-herd` computes a [`HerdView`] from the nodes' tips;
//! the backend publishes it as the `herd` event and the `get_herd` snapshot.
//!
//! Heights are `u32`, as zebrad's are; a fork's height is always the first block where the
//! two branches differ, the block after their last common one.

use std::{fmt, num::ParseIntError, time::SystemTime};

use serde::{Deserialize, Serialize};

use crate::{Level, Network, NodeId};

/// A block: its height and its hash, hex as zebrad writes it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BlockRef {
    pub height: u32,
    pub hash: String,
}

/// A build of a node's program: the first 64 bits of the sha256 of the binary it executed
/// ([`crate::BuildId`]). It travels as 16 hex digits, since a JSON number loses the low bits of
/// a `u64` in the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct BuildTag(pub u64);

impl BuildTag {
    /// The tag of a node whose binary is not hashed yet: its kind alone tells its family.
    pub const UNKNOWN: BuildTag = BuildTag(0);
}

impl From<BuildTag> for String {
    fn from(tag: BuildTag) -> String {
        format!("{:016x}", tag.0)
    }
}

impl TryFrom<String> for BuildTag {
    type Error = ParseIntError;

    fn try_from(hex: String) -> Result<Self, Self::Error> {
        u64::from_str_radix(&hex, 16).map(BuildTag)
    }
}

/// The consensus code a node runs: its implementation and the build of it. Two families that
/// split are two builds that disagree, not one node that is wrong: two zebrad releases, or
/// two picked files of one name but other contents, are families of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "family", rename_all = "snake_case")]
pub enum Family {
    Zebra { build: BuildTag },
    Zakura { build: BuildTag },
}

impl Family {
    /// The implementation's name: "Zebra" or "Zakura".
    pub fn kind_label(self) -> &'static str {
        match self {
            Family::Zebra { .. } => "Zebra",
            Family::Zakura { .. } => "Zakura",
        }
    }

    pub fn build(self) -> BuildTag {
        match self {
            Family::Zebra { build } | Family::Zakura { build } => build,
        }
    }

    /// Whether `other` is a build of the same implementation.
    pub fn same_kind(self, other: Family) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&other)
    }
}

/// The state of one network's herd. When several hold, the first of Off, Checking, Split,
/// Stalled, Single, Degraded and Agreed applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HerdState {
    /// Fewer than two witnesses: nothing to compare, and no herd words anywhere.
    Off,
    /// No witness is through probation yet.
    Checking,
    /// One witness at the tip; the others are catching up or not running.
    Single,
    /// Every running witness agrees.
    Agreed,
    /// A majority agrees; the others are behind, stuck, catching up, restarting or silent.
    Degraded,
    /// A witness is on another chain.
    Split,
    /// No witness at the tip saw a new block for 12 block spacings.
    Stalled,
}

/// Why a node takes no part in this round.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExcludedWhy {
    /// Stopped, or failed and waiting for the user.
    Stopped,
    /// Starting for the first time this session.
    Starting,
    /// Starting again, after a crash or a restart: it still counts in "of n".
    Restarting,
    Stopping,
    /// Halted at its release's end of support.
    EndOfSupport,
    /// Running, but its RPC has not answered recently: it still counts in "of n".
    NoStats,
    /// Running another network than its herd's: its zebrad.toml was edited by hand, or its
    /// network changed in Settings and it has not been started again.
    OtherNetwork,
}

/// Which side of a split a forked node is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// A majority of the witnesses is on the other branch.
    Minority,
    /// No branch has a majority: Zeal can't tell which is right.
    NoMajority,
    /// The split lines up with implementations (or builds of one): they disagree about the
    /// rules, and Zeal counts no nodes.
    Implementations,
}

/// Where a node stands against the herd's main branch. Heights of forks and races are the
/// first block that differs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "relation", rename_all = "snake_case")]
pub enum Relation {
    /// Not part of this round.
    Excluded { why: ExcludedWhy },
    /// Not through probation yet: syncing, or not yet at the tip for long. `same_chain` is
    /// what its one placement read said, `None` before it.
    CatchingUp {
        progress: f64,
        same_chain: Option<bool>,
    },
    /// On the main branch, at most 2 blocks below its top.
    InAgreement { behind: u32 },
    /// On a competing block at `at`, which the next block settles: normal.
    Racing { at: u32 },
    /// On the main branch, more than 2 blocks behind for a while, and still advancing.
    Lagging { blocks: u32 },
    /// Its tip has not moved while the main branch gained blocks. `replaced_block`: it holds
    /// a block at `at` the other nodes replaced.
    Stalled { at: u32, replaced_block: bool },
    /// On a branch of its own since `at`: `own` blocks long, against `main` on the main
    /// branch. `deep`: its own branch is longer than 1,000 blocks, past zebrad's rollback
    /// window, so the node can't rejoin by itself. `bound`: the fork search found no common
    /// block within 1,000 blocks of the lower top, so the fork is at `at` or below it; such a
    /// fork is always deep.
    Forked {
        at: u32,
        own: u32,
        main: u32,
        side: Side,
        deep: bool,
        bound: bool,
    },
    /// Its probes failed for two rounds, or it suddenly reports the genesis block.
    Unknown,
}

/// One node in a network's herd.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeInHerd {
    pub id: NodeId,
    pub name: String,
    pub family: Family,
    /// Its program for people ([`crate::NodeProgram::label`]), which names its family when
    /// the herd runs more than one build of its kind.
    pub program: String,
    /// Its best block, from its latest statistics.
    pub tip: Option<BlockRef>,
    pub relation: Relation,
    pub level: Level,
    /// A few words for its card: "agrees", "15 blocks behind", "stuck at block 3,551,190".
    pub word: String,
    /// The same with its name, for the herd's sentence: "Zebra · Mainnet 2 is 15 blocks
    /// behind".
    pub sentence: String,
}

/// A chain some of the nodes follow.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Branch {
    /// The first height where it differs from the main branch; `None` for the main branch.
    pub fork_at: Option<u32>,
    /// Whether the fork search found no common block within 1,000 blocks.
    pub deep: bool,
    /// Its highest block.
    pub top: BlockRef,
    /// The nodes on it, the one at the top first.
    pub nodes: Vec<NodeId>,
}

/// Two groups of a network's nodes on chains that differ more than 3 blocks below the lower
/// of their tops, which a race at the tips never does (docs/HERD.md, Splits). Unlike a
/// [`Branch`], it also covers the nodes still syncing, and its search goes down to genesis.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Split {
    /// The nodes on each side, the one at its top first; side `a` has at least as many.
    pub a: Vec<NodeId>,
    pub b: Vec<NodeId>,
    pub tip_a: BlockRef,
    pub tip_b: BlockRef,
    /// The highest block both sides have; `None` when even their genesis blocks differ.
    pub last_common: Option<BlockRef>,
    /// The first height where they differ, one above the last common block, with side `a`'s
    /// hash there and side `b`'s.
    pub first_divergent: (u32, String, String),
    /// The lower side has more than 1,000 blocks of its own above the last common block, past
    /// zebrad's rollback window: neither side's nodes can switch to the other by themselves.
    pub past_rollback: bool,
}

/// One network's herd, as the overview shows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HerdView {
    pub network: Network,
    pub state: HerdState,
    pub level: Level,
    /// The main branch's top.
    pub top: Option<BlockRef>,
    /// The target block spacing at the top, in seconds: 75 before NU7, 25 from it.
    pub spacing_secs: u32,
    /// The spacing the time rules use: the measured one, between the target and three times
    /// it.
    pub effective_spacing_secs: u32,
    /// One sentence: "Your 3 Mainnet nodes agree on block 3,551,204". Empty while Off.
    pub headline: String,
    /// The network's full nodes, in the node list's order.
    pub nodes: Vec<NodeInHerd>,
    /// The main branch first.
    pub branches: Vec<Branch>,
    /// Every pair of chains the running nodes split on, syncing nodes included. A split the
    /// round could not check again (a probe failed, a node not answering) stays as it was.
    #[serde(default)]
    pub splits: Vec<Split>,
    pub updated_at: SystemTime,
}

impl HerdView {
    /// The view of a network without a herd.
    pub fn off(network: Network, now: SystemTime) -> Self {
        HerdView {
            network,
            state: HerdState::Off,
            level: Level::Neutral,
            top: None,
            spacing_secs: 0,
            effective_spacing_secs: 0,
            headline: String::new(),
            nodes: Vec::new(),
            branches: Vec::new(),
            splits: Vec::new(),
            updated_at: now,
        }
    }

    /// The node with `id`, if it is in this herd.
    pub fn node(&self, id: &NodeId) -> Option<&NodeInHerd> {
        self.nodes.iter().find(|node| &node.id == id)
    }
}

impl fmt::Display for HerdState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            HerdState::Off => "off",
            HerdState::Checking => "checking",
            HerdState::Single => "single",
            HerdState::Agreed => "agreed",
            HerdState::Degraded => "degraded",
            HerdState::Split => "split",
            HerdState::Stalled => "stalled",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_travel_with_tagged_relations() {
        let id = NodeId::new("zebrad-mainnet").unwrap();
        let view = HerdView {
            nodes: vec![NodeInHerd {
                id: id.clone(),
                name: "Zebra · Mainnet".into(),
                family: Family::Zebra {
                    build: BuildTag(0x3f2a_1b9c_4d5e_6f70),
                },
                program: "Zebra 7.0.0 (bundled)".into(),
                tip: Some(BlockRef {
                    height: 3_551_204,
                    hash: "00ab".into(),
                }),
                relation: Relation::Forked {
                    at: 3_551_201,
                    own: 4,
                    main: 3,
                    side: Side::Minority,
                    deep: false,
                    bound: false,
                },
                level: Level::Problem,
                word: "on a different chain since block 3,551,201".into(),
                sentence: String::new(),
            }],
            ..HerdView::off(Network::Mainnet, SystemTime::UNIX_EPOCH)
        };
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["state"], "off");
        assert_eq!(json["nodes"][0]["relation"]["relation"], "forked");
        assert_eq!(json["nodes"][0]["relation"]["side"], "minority");
        assert_eq!(json["nodes"][0]["family"]["family"], "zebra");
        assert_eq!(json["nodes"][0]["family"]["build"], "3f2a1b9c4d5e6f70");
        let back: HerdView = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back, view);
        assert!(back.node(&id).is_some());
        // A view from before the split check has no splits.
        let mut older = json;
        older.as_object_mut().unwrap().remove("splits");
        assert_eq!(serde_json::from_value::<HerdView>(older).unwrap(), view);
    }

    #[test]
    fn a_split_travels_with_its_blocks() {
        let block = |height: u32, hash: &str| BlockRef {
            height,
            hash: hash.into(),
        };
        let split = Split {
            a: vec![NodeId::new("zebrad-mainnet").unwrap()],
            b: vec![NodeId::new("zakura-mainnet").unwrap()],
            tip_a: block(3_551_204, "00aa"),
            tip_b: block(3_551_203, "00bb"),
            last_common: Some(block(3_551_190, "00cc")),
            first_divergent: (3_551_191, "00dd".into(), "00ee".into()),
            past_rollback: false,
        };
        let json = serde_json::to_value(&split).unwrap();
        assert_eq!(
            json["first_divergent"],
            serde_json::json!([3_551_191, "00dd", "00ee"])
        );
        assert_eq!(json["last_common"]["height"], 3_551_190);
        assert_eq!(serde_json::from_value::<Split>(json).unwrap(), split);
    }
}
