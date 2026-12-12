//! What a node is to the herd, from its kind and the build it runs: its family (docs/HERD.md,
//! Roles). Every kind Zeal runs, zebrad on any channel and Zakura, has its own peers and
//! validation, so every node counts when Zeal says "k of n agree".

use launcher_types::{
    NodeKind,
    herd::{BuildTag, Family},
};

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
