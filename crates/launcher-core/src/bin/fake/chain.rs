//! fake-zebrad's chain: a tip, and a hash for each height up to it. Included by fake-zebrad
//! with `#[path]`, and by tests that compare its answers.
//!
//! Without `FAKE_ZEBRAD_CHAIN` and `FAKE_ZEBRAD_CONTROL` the tip stays at [`TIP`] and every
//! fake has the same blocks. With either, the chain is scripted ([`Chain`]): its tip moves at a
//! rate from a start height and can stop at a height, and above a fork height its hashes
//! follow a seed of its own, so two fakes on different seeds split there. The control file is
//! read again at each call, so a test can split, heal or stall a chain while it runs.

// Tests include this file for its hashes only.
#![cfg_attr(test, allow(dead_code))]

use std::{io::Read, path::Path, time::Duration};

/// fake-zebrad's height (`getblockchaininfo`'s `blocks`) unless its chain is scripted.
pub const TIP: u64 = 2_500_000;

/// The most bytes a control file may hold: a longer one fails the calls that read it.
pub const MAX_CONTROL: u64 = 4_096;

/// The fastest `rate` a chain takes, in blocks a second.
const MAX_RATE: f64 = 1_000.0;

/// The hash of the block at `height`, in zebrad's display order (`getblockhash`): 32 bytes as
/// 64 hex digits, from a mix of the height so neighbours differ everywhere.
pub fn block_hash(height: u64) -> String {
    hash_on(height, 0)
}

/// The hash of the block at `height` on the chain of `seed`, where seed 0 is [`block_hash`]'s.
/// At one height each seed has a hash of its own, as each step of the mix is a bijection.
fn hash_on(height: u64, seed: u64) -> String {
    let salt = seed.wrapping_mul(0xD6E8_FEB8_6659_FD93);
    (0..4u64)
        .map(|word| {
            let mixed = (height ^ word.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ salt)
                .wrapping_mul(0xBF58_476D_1CE4_E5B9)
                .rotate_left(31)
                .wrapping_mul(0x94D0_49BB_1331_11EB);
            format!("{mixed:016x}")
        })
        .collect()
}

/// A scripted chain: `FAKE_ZEBRAD_CHAIN`'s keys, with the control file's over them.
#[derive(Clone, Debug, PartialEq)]
pub struct Chain {
    /// `start`: the tip at start-up.
    pub start: u64,
    /// `rate`: blocks a second, from start-up.
    pub rate: f64,
    /// `headers_ahead`: how far `headers` and `estimatedheight` are above the tip.
    pub headers_ahead: u64,
    /// `stall_at`: the height the tip stops at, if any (`none` clears it).
    pub stall_at: Option<u64>,
    /// `fork_at`: the last block every seed shares.
    pub fork_at: u64,
    /// `fork_seed`: the chain above `fork_at`, where 0 is the unscripted fake's.
    pub fork_seed: u64,
    /// `ready_at`: the height from which `/ready` answers 200.
    pub ready_at: u64,
    /// `connections`: `getinfo`'s peer count.
    pub connections: u64,
}

impl Default for Chain {
    /// The unscripted fake's chain: its tip still at [`TIP`], with eight peers.
    fn default() -> Self {
        Self {
            start: TIP,
            rate: 0.0,
            headers_ahead: 0,
            stall_at: None,
            fork_at: 0,
            fork_seed: 0,
            ready_at: 0,
            connections: 8,
        }
    }
}

impl Chain {
    /// Sets the `key=value` entries of `spec`, separated by commas or lines. Heights fit
    /// zebrad's `u32`; `rate` is a decimal up to 1,000, with or without `/s`.
    pub fn apply(&mut self, spec: &str) -> Result<(), String> {
        let entries = spec.split([',', '\n']).map(str::trim);
        for entry in entries.filter(|entry| !entry.is_empty()) {
            let (key, value) = entry
                .split_once('=')
                .ok_or_else(|| format!("{entry:?} is not key=value"))?;
            let (key, value) = (key.trim(), value.trim());
            let wrong = |err: &dyn std::fmt::Display| format!("{key}={value}: {err}");
            let height = || {
                value
                    .parse::<u32>()
                    .map(u64::from)
                    .map_err(|err| wrong(&err))
            };
            match key {
                "start" => self.start = height()?,
                "rate" => self.rate = rate(value).map_err(|err| wrong(&err))?,
                "headers_ahead" => self.headers_ahead = height()?,
                "stall_at" if value == "none" => self.stall_at = None,
                "stall_at" => self.stall_at = Some(height()?),
                "fork_at" => self.fork_at = height()?,
                "fork_seed" => self.fork_seed = value.parse().map_err(|err| wrong(&err))?,
                "ready_at" => self.ready_at = height()?,
                "connections" => self.connections = height()?,
                _ => return Err(format!("unknown key {key:?}")),
            }
        }
        Ok(())
    }

    /// The tip `elapsed` after start-up: `rate` blocks a second from `start`, up to `stall_at`.
    pub fn tip(&self, elapsed: Duration) -> u64 {
        // `as` saturates, and the product is finite and not negative: `rate` was checked.
        let mined = (self.rate * elapsed.as_secs_f64()).floor() as u64;
        let tip = self.start.saturating_add(mined);
        self.stall_at.map_or(tip, |stall| tip.min(stall))
    }

    /// The hash of the block at `height`: [`block_hash`]'s up to `fork_at`, the seed's above.
    pub fn hash(&self, height: u64) -> String {
        match height > self.fork_at {
            true => hash_on(height, self.fork_seed),
            false => block_hash(height),
        }
    }
}

/// A `rate`: a decimal from 0 to [`MAX_RATE`], with or without `/s`.
fn rate(value: &str) -> Result<f64, String> {
    let rate: f64 = (value.strip_suffix("/s").unwrap_or(value))
        .parse()
        .map_err(|err| format!("{err}"))?;
    // Not a NaN either: it is in no range.
    if !(0.0..=MAX_RATE).contains(&rate) {
        return Err(format!("not from 0 to {MAX_RATE}"));
    }
    Ok(rate)
}

/// The scripted chain, read now: `FAKE_ZEBRAD_CHAIN`, with the keys of the file
/// `FAKE_ZEBRAD_CONTROL` names over it. `None` without either variable; the error's text when
/// the file cannot be read or either has a wrong entry.
pub fn scripted() -> Result<Option<Chain>, String> {
    let spec = std::env::var("FAKE_ZEBRAD_CHAIN").ok();
    let control = std::env::var_os("FAKE_ZEBRAD_CONTROL");
    if spec.is_none() && control.is_none() {
        return Ok(None);
    }
    let mut chain = Chain::default();
    if let Some(spec) = spec {
        (chain.apply(&spec)).map_err(|err| format!("FAKE_ZEBRAD_CHAIN: {err}"))?;
    }
    if let Some(path) = control {
        (read_control(Path::new(&path)).and_then(|text| chain.apply(&text)))
            .map_err(|err| format!("the control file: {err}"))?;
    }
    Ok(Some(chain))
}

/// The control file's text, of at most [`MAX_CONTROL`] bytes.
fn read_control(path: &Path) -> Result<String, String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_CONTROL + 1).read_to_string(&mut text))
        .map_err(|err| err.to_string())?;
    if u64::try_from(text.len()).map_or(true, |len| len > MAX_CONTROL) {
        return Err(format!("over {MAX_CONTROL} bytes"));
    }
    Ok(text)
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

    /// Every key is read, `rate` with or without `/s`, and `stall_at=none` clears a stall.
    #[test]
    fn a_spec_sets_each_key() {
        let mut chain = Chain::default();
        chain
            .apply("start=100, rate=2.5/s,headers_ahead=7\nstall_at=150,fork_at=120,fork_seed=9,ready_at=140,connections=3")
            .expect("a valid spec");
        assert_eq!(
            chain,
            Chain {
                start: 100,
                rate: 2.5,
                headers_ahead: 7,
                stall_at: Some(150),
                fork_at: 120,
                fork_seed: 9,
                ready_at: 140,
                connections: 3,
            }
        );
        chain.apply("rate=4,stall_at=none,,").expect("a valid spec");
        assert_eq!((chain.rate, chain.stall_at), (4.0, None));
    }

    /// A wrong entry is refused: a spec is a test's own, so a typo must show.
    #[test]
    fn a_wrong_entry_is_refused() {
        for spec in [
            "tip=5",
            "start",
            "start=-1",
            "start=4294967296",
            "rate=-1",
            "rate=1001",
            "rate=NaN",
            "rate=inf",
            "fork_seed=x",
        ] {
            assert!(Chain::default().apply(spec).is_err(), "{spec}");
        }
    }

    /// The tip moves `rate` blocks a second from `start` and stops at `stall_at`.
    #[test]
    fn the_tip_moves_at_its_rate_up_to_its_stall() {
        let mut chain = Chain::default();
        assert_eq!(
            chain.tip(Duration::from_secs(3_600)),
            TIP,
            "still by default"
        );
        chain.apply("start=100,rate=2").expect("a valid spec");
        assert_eq!(chain.tip(Duration::ZERO), 100);
        assert_eq!(chain.tip(Duration::from_millis(1_499)), 102);
        assert_eq!(chain.tip(Duration::from_secs(10)), 120);
        chain.apply("stall_at=110").expect("a valid spec");
        assert_eq!(chain.tip(Duration::from_secs(10)), 110);
        assert_eq!(chain.tip(Duration::from_secs(1)), 102);
        chain.apply("rate=1000").expect("a valid spec");
        assert_eq!(chain.tip(Duration::MAX), 110, "a long run saturates");
    }

    /// Chains on different seeds share the blocks up to `fork_at` and differ above it; seed 0
    /// is the unscripted fake's chain.
    #[test]
    fn seeds_share_the_blocks_up_to_the_fork() {
        let seeded = |seed: u64| {
            let mut chain = Chain::default();
            chain
                .apply(&format!("fork_at=50,fork_seed={seed}"))
                .expect("a valid spec");
            chain
        };
        let (main, left, right) = (seeded(0), seeded(1), seeded(2));
        for height in [0, 49, 50] {
            assert_eq!(left.hash(height), main.hash(height), "{height}");
            assert_eq!(right.hash(height), main.hash(height), "{height}");
        }
        for height in [51, 52, 1_000] {
            assert_eq!(main.hash(height), block_hash(height));
            assert_ne!(left.hash(height), main.hash(height), "{height}");
            assert_ne!(right.hash(height), left.hash(height), "{height}");
        }
    }
}
