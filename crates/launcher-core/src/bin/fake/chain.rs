//! fake-zebrad's chain: a tip, a hash for each height up to it, and the blocks `getblock <hash> 2`
//! knows. Included by fake-zebrad with `#[path]`, and by tests that compare its answers.

#![allow(dead_code)]

use serde_json::{Value, json};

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

/// The blocks `getblock <hash> 2` knows, by the first byte of their hash in display order (the
/// last in P2P order), each with its coinbase's text: a Zebra template's, benign; a hostile one,
/// with Zakura's mark among bidi and control characters; and one whose answer passes 1 MiB.
pub const BLOCKS: [(u8, &str); 3] = [
    (0xb1, "🦓: Foundry USA"),
    (0xb2, "\u{202e}🌸: Evil\u{200f}\x07Pool\x1b[31m\n\t\0"),
    (0xb3, "🦓: large"),
];

/// `getblock <hash> 2`'s result for one of [`BLOCKS`]: at height [`TIP`] with 3 confirmations, a
/// v5 coinbase whose script is the height's push and then the text in one push; the last block
/// also has a 1.2 MB transaction. `None` for any other hash.
pub fn block(hash: &str) -> Option<Value> {
    let first = u8::from_str_radix(hash.get(..2)?, 16).ok()?;
    let (at, text) = BLOCKS
        .iter()
        .enumerate()
        .find(|(_, (byte, _))| *byte == first)?;
    let push = u8::try_from(text.1.len()).expect("a text of fewer than 76 bytes");
    let height = TIP.to_le_bytes();
    let script = [&[3][..], &height[..3], &[push], text.1.as_bytes()].concat();
    let script: String = script.iter().map(|byte| format!("{byte:02x}")).collect();
    let coinbase =
        json!({ "version": 5, "vin": [{ "coinbase": script, "sequence": u32::MAX }], "vout": [] });
    let mut tx = vec![coinbase];
    if at == 2 {
        tx.push(json!({ "version": 5, "hex": "00".repeat(600_000) }));
    }
    Some(json!({ "hash": hash, "confirmations": 3, "height": TIP, "version": 4, "tx": tx }))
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
