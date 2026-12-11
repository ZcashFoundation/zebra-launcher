//! What a node is to the herd, from its kind and the build it runs: its vote and its family
//! (docs/HERD.md, Roles).

use launcher_types::{
    NodeKind,
    herd::{BuildTag, Family, Vote},
};

/// Whether a node of `kind` counts when Zeal says "k of n agree": zebrad (on any channel) and
/// Zakura have their own peers and validation, so both count.
pub fn vote(kind: NodeKind) -> Vote {
    match kind {
        NodeKind::Zebrad | NodeKind::Zakura => Vote::Witness,
    }
}

/// The consensus code a node of `kind` runs: one family per build of its binary. A node whose
/// binary is not hashed yet (`None`) has [`BuildTag::UNKNOWN`], so until then its kind alone
/// tells its family.
pub fn family(kind: NodeKind, build: Option<BuildTag>) -> Family {
    let build = build.unwrap_or(BuildTag::UNKNOWN);
    match kind {
        NodeKind::Zebrad => Family::Zebra { build },
        NodeKind::Zakura => Family::Zakura { build },
    }
}
