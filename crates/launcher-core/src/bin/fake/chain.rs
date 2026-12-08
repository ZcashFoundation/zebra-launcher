//! fake-zebrad's chain: a tip, and a hash for each height up to it. Included by fake-zebrad
//! with `#[path]`, and by tests that compare its answers.

#![allow(dead_code)]

/// fake-zebrad's height (`getblockchaininfo`'s `blocks`).
pub const TIP: u64 = 2_500_000;

/// The hash of the block at `height`, in zebrad's display order (`getblockhash`): 32 bytes as
/// 64 hex digits, from a mix of the height so neighbours differ everywhere.
pub fn block_hash(height: u64) -> String {
    (0..4u64)
        .map(|word| {
            let mixed = (height ^ word.wrapping_mul(0x9E37_79B9_7F4A_7C15))
                .wrapping_mul(0xBF58_476D_1CE4_E5B9)
                .rotate_left(31)
                .wrapping_mul(0x94D0_49BB_1331_11EB);
            format!("{mixed:016x}")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_differ() {
        assert_eq!(block_hash(7).len(), 64);
        assert_ne!(block_hash(7), block_hash(8));
        assert_eq!(block_hash(7), block_hash(7));
    }
}
