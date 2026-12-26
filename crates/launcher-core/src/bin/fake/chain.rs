//! fake-zebrad's chain: a tip, a hash for each height up to it, and the blocks `getblock <hash> 2`
//! knows. Included by fake-zebrad with `#[path]`, and by tests that compare its answers.
//!
//! Without `FAKE_ZEBRAD_CHAIN` and `FAKE_ZEBRAD_CONTROL` the tip stays at [`TIP`] and every
//! fake has the same blocks. With either, the chain is scripted ([`Chain`]): its tip moves at a
//! rate from a start height and can stop at a height, and above a fork height its hashes
//! follow a seed of its own, so two fakes on different seeds split there. The control file is
//! read again at each call, so a test can split, heal or stall a chain while it runs.

// Each includer uses a part of it: the tests their hashes or blocks, fake-zebrad the rest.
#![allow(dead_code)]

use std::{io::Read, path::Path, time::Duration};

use serde_json::{Value, json};

/// The clock `epoch_ms` counts on, read alike by every process: the monotonic clock on Unix,
/// which no step of the wall clock moves, and the Unix time elsewhere. On the wall clock, a step
/// back moved every fake's schedule at once, so a block one fake had already shown came that
/// much later on a fake that shows it later (one WSL2 machine stepped it back 2 s every 30 s).
pub fn schedule_clock() -> Duration {
    #[cfg(unix)]
    {
        nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC)
            .map(Duration::from)
            .unwrap_or_default()
    }
    #[cfg(not(unix))]
    {
        (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)).unwrap_or_default()
    }
}

/// fake-zebrad's height (`getblockchaininfo`'s `blocks`) unless its chain is scripted.
pub const TIP: u64 = 2_500_000;

/// The most bytes a control file may hold: a longer one fails the calls that read it.
pub const MAX_CONTROL: u64 = 4_096;

/// The fastest `rate` a chain takes, in blocks a second.
const MAX_RATE: f64 = 1_000.0;

/// The longest `lag_ms` and `jitter_ms`.
const MAX_DELAY_MS: u64 = 10_000;

/// The most entries `sizes` takes, and the largest: Zcash's largest block.
const MAX_SIZES: usize = 16;
const MAX_SIZE: u32 = 2_000_000;

/// `getblock`'s size of each block without `sizes`.
const SIZE: u32 = 1_500;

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
    /// `epoch_ms`: the time in ms on [`schedule_clock`] the tip moves from instead of start-up,
    /// so fakes share one schedule.
    pub epoch_ms: Option<u64>,
    /// `lag_ms`: how much later than its schedule each block shows on this fake.
    pub lag_ms: u64,
    /// `jitter_ms`: up to this much more for each block, from its height and `fork_seed`.
    pub jitter_ms: u64,
    /// `skip`: every `skip`-th height shows only through its child; 0 for none.
    pub skip: u64,
    /// `sizes`: `getblock`'s sizes in bytes, `/`-separated, taken in turn by height.
    pub sizes: Vec<u32>,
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
            epoch_ms: None,
            lag_ms: 0,
            jitter_ms: 0,
            skip: 0,
            sizes: Vec::new(),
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
                "epoch_ms" => self.epoch_ms = Some(value.parse().map_err(|err| wrong(&err))?),
                "lag_ms" => self.lag_ms = delay(value).map_err(|err| wrong(&err))?,
                "jitter_ms" => self.jitter_ms = delay(value).map_err(|err| wrong(&err))?,
                "skip" => self.skip = height()?,
                "sizes" => self.sizes = sizes(value).map_err(|err| wrong(&err))?,
                _ => return Err(format!("unknown key {key:?}")),
            }
        }
        Ok(())
    }

    /// The tip `elapsed` after start-up, or after `epoch_ms`: the `n`th block after `start` is
    /// mined `n / rate` seconds in and shows `lag_ms` and its jitter later, once the blocks
    /// below it show; up to `stall_at`; a `skip`-th height shows as its parent.
    pub fn tip(&self, elapsed: Duration) -> u64 {
        let shown = elapsed.saturating_sub(Duration::from_millis(self.lag_ms));
        // `as` saturates, and the product is finite and not negative: `rate` was checked.
        let mined = |by: Duration| (self.rate * by.as_secs_f64()).floor() as u64;
        let surely = mined(shown.saturating_sub(Duration::from_millis(self.jitter_ms)));
        // At most 1,000 blocks a second over 10 s of jitter. A block count is exact as an `f64`
        // up to 2^53, far beyond what a test runs.
        let late = (self.jitter_ms > 0)
            .then(|| surely.saturating_add(1)..=mined(shown))
            .into_iter()
            .flatten()
            .find(|&n| {
                let at = n as f64 / self.rate * 1_000.0 + self.jitter(self.start.saturating_add(n));
                at > shown.as_secs_f64() * 1_000.0
            });
        let tip = self
            .start
            .saturating_add(late.map_or(mined(shown), |n| n - 1));
        let tip = self.stall_at.map_or(tip, |stall| tip.min(stall));
        match self.skip {
            skip if skip > 0 && tip > self.start && tip.is_multiple_of(skip) => tip - 1,
            _ => tip,
        }
    }

    /// The extra delay of the block at `height`, in ms below `jitter_ms`.
    pub fn jitter(&self, height: u64) -> f64 {
        let mut mixed =
            (height ^ self.fork_seed.rotate_left(32)).wrapping_add(0x9E37_79B9_7F4A_7C15);
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        // Below `MAX_DELAY_MS`: exact as an `f64`.
        ((mixed ^ (mixed >> 31)) % self.jitter_ms.max(1)) as f64
    }

    /// `getblock`'s size of the block at `height`, and its transaction count: one per 2,500 B.
    pub fn size(&self, height: u64) -> (u32, u32) {
        let len = u64::try_from(self.sizes.len()).unwrap_or(1).max(1);
        // Below `sizes.len()`, a `usize`.
        let size = self
            .sizes
            .get((height % len) as usize)
            .copied()
            .unwrap_or(SIZE);
        (size, 1 + size / 2_500)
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

/// A `lag_ms` or `jitter_ms`: up to [`MAX_DELAY_MS`].
fn delay(value: &str) -> Result<u64, String> {
    match value.parse::<u64>().map_err(|err| err.to_string())? {
        ms if ms > MAX_DELAY_MS => Err(format!("over {MAX_DELAY_MS}")),
        ms => Ok(ms),
    }
}

/// `sizes`: up to [`MAX_SIZES`] sizes of up to [`MAX_SIZE`] bytes, `/`-separated.
fn sizes(value: &str) -> Result<Vec<u32>, String> {
    let sizes = value
        .split('/')
        .map(|size| match size.trim().parse::<u32>() {
            Ok(size) if size <= MAX_SIZE => Ok(size),
            Ok(_) => Err(format!("{size} is over {MAX_SIZE}")),
            Err(err) => Err(format!("{size}: {err}")),
        });
    let sizes = sizes.collect::<Result<Vec<_>, _>>()?;
    match sizes.len() {
        1..=MAX_SIZES => Ok(sizes),
        _ => Err(format!("not 1 to {MAX_SIZES} sizes")),
    }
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

    /// Every key is read, `rate` with or without `/s`, and `stall_at=none` clears a stall.
    #[test]
    fn a_spec_sets_each_key() {
        let mut chain = Chain::default();
        chain
            .apply("start=100, rate=2.5/s,headers_ahead=7\nstall_at=150,fork_at=120,fork_seed=9,ready_at=140,connections=3,epoch_ms=1800000000000,lag_ms=1500,jitter_ms=40,skip=5,sizes=19999/20000/300001")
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
                epoch_ms: Some(1_800_000_000_000),
                lag_ms: 1_500,
                jitter_ms: 40,
                skip: 5,
                sizes: vec![19_999, 20_000, 300_001],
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
            "lag_ms=10001",
            "jitter_ms=-1",
            "sizes=",
            "sizes=2000001",
            "sizes=1/2/3/4/5/6/7/8/9/10/11/12/13/14/15/16/17",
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

    /// A block shows `lag_ms` after its schedule, and up to `jitter_ms` more, once the blocks
    /// below it show; a `skip`-th height shows as its parent; `sizes` go in turn by height.
    #[test]
    fn blocks_show_late_by_their_lag_and_jitter_and_skips_show_through_their_child() {
        let mut chain = Chain::default();
        chain
            .apply("start=100,rate=1,lag_ms=1500")
            .expect("a valid spec");
        let ms = Duration::from_millis;
        assert_eq!(chain.tip(ms(2_499)), 100);
        assert_eq!(chain.tip(ms(2_500)), 101);
        assert_eq!(chain.tip(ms(3_500)), 102);

        chain.apply("lag_ms=0,jitter_ms=900").expect("a valid spec");
        let mut shown = Vec::new();
        for at in (0..=20_000).step_by(10) {
            let tip = chain.tip(ms(at));
            assert!(
                tip >= 100 + at / 1_000 - 1 && tip <= 100 + at / 1_000,
                "{at}: {tip}"
            );
            assert!(shown.last().is_none_or(|&last| last <= tip), "never back");
            shown.push(tip);
        }
        let delays: Vec<_> = (101..121).map(|height| chain.jitter(height)).collect();
        assert!(delays.iter().all(|&delay| (0.0..900.0).contains(&delay)));
        assert!(
            delays.windows(2).any(|pair| pair[0] != pair[1]),
            "{delays:?}"
        );

        chain.apply("jitter_ms=0,skip=5").expect("a valid spec");
        let tips: Vec<_> = (0..8)
            .map(|secs| chain.tip(Duration::from_secs(secs)))
            .collect();
        assert_eq!(tips, [100, 101, 102, 103, 104, 104, 106, 107]);

        assert_eq!(chain.size(7), (1_500, 1));
        chain
            .apply("sizes=1000/50000/400000")
            .expect("a valid spec");
        let sizes: Vec<_> = (0..4).map(|height| chain.size(height)).collect();
        assert_eq!(
            sizes,
            [(1_000, 1), (50_000, 21), (400_000, 161), (1_000, 1)]
        );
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
