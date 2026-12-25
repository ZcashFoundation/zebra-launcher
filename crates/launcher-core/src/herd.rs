//! The nodes Zeal runs together (docs/HERD.md): the agreement actors that compare the nodes'
//! chains ([`agreement`]) and the probes they ask ([`tips`]).

pub mod agreement;
pub mod tips;

#[cfg(test)]
mod tests;

pub use agreement::{HerdConfig, HerdHandle, MemberInput, NETWORKS, members_of, spawn};
