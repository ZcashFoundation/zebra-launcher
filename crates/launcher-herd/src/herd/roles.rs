//! What a node is to the herd, from its kind and program: its vote and its family
//! (docs/HERD.md, Roles).

use launcher_types::{
    NodeKind, NodeProgram,
    herd::{Family, Vote},
};

/// Whether a node of `kind` counts when Zeal says "k of n agree": zebrad (on any channel) and
/// Zakura have their own peers and validation, so both count.
pub fn vote(kind: NodeKind) -> Vote {
    match kind {
        NodeKind::Zebrad | NodeKind::Zakura => Vote::Witness,
    }
}

/// The consensus code a node of `kind` running `program` has: for zebrad, its bundled
/// channel. A release or a picked file counts as Stable until the herd tells builds apart by
/// their hash (DESIGN-M3-M6 3.5).
pub fn family(kind: NodeKind, program: &NodeProgram) -> Family {
    match kind {
        NodeKind::Zebrad => Family::Zebra {
            channel: program.channel().unwrap_or_default(),
        },
        NodeKind::Zakura => Family::Zakura,
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::ZebradChannel;

    use super::*;

    #[test]
    fn zebrad_on_every_channel_and_zakura_are_witnesses() {
        for program in [
            NodeProgram::Bundled,
            NodeProgram::BundledBeta,
            NodeProgram::BundledNightly,
        ] {
            assert_eq!(vote(NodeKind::Zebrad), Vote::Witness);
            assert_eq!(
                Some(family(NodeKind::Zebrad, &program)),
                program.channel().map(|channel| Family::Zebra { channel })
            );
        }
        assert_ne!(
            family(NodeKind::Zebrad, &NodeProgram::Bundled),
            family(NodeKind::Zebrad, &NodeProgram::BundledBeta),
            "channels are families of their own"
        );
        assert_eq!(vote(NodeKind::Zakura), Vote::Witness);
        assert_eq!(
            family(NodeKind::Zakura, &NodeProgram::Bundled),
            Family::Zakura
        );
        let _ = ZebradChannel::Stable;
    }
}
