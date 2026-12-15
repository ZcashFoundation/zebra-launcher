//! A short history of the node statistics the RPC monitor publishes, for the dashboard's
//! charts and rates. Pure Rust, tested natively.

use std::time::{Duration, SystemTime};

use launcher_types::{NodeStats, PeerInfo};

/// How many samples are kept: four hours of the monitor's tips, every 10 s. A sample is filed
/// per tip answer (`NodeStats::updated_at`), so a shorter poll would hold less than 4 h.
pub const MAX_SAMPLES: usize = 4 * 60 * 60 / 10;

/// A block rate needs at least this much time between the first and last sample of a window.
pub const MIN_RATE_SPAN: Duration = Duration::from_secs(30);

/// The window of the sync hero's rate and ETA, fixed so the figures do not move with the
/// range control (the whole history while it is shorter).
pub const HERO_RATE_WINDOW: Duration = Duration::from_secs(15 * 60);

/// How long after a peer list its counts by direction still stand for a time
/// ([`StatsHistory::peer_split_at`]): twice the 60 s between the Dashboard's asks, so each
/// sample of a time the list was asked for gets them, and a sample long after the asks stopped
/// does not.
pub const PEER_LIST_REACH: Duration = Duration::from_secs(120);

/// How many peer lists are kept: four hours of the Dashboard's asks every 60 s.
pub const MAX_PEER_LISTS: usize = 4 * 60 * 60 / 60;

/// One published statistics value, reduced to the fields the dashboard plots.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    /// When zebrad answered: `NodeStats::updated_at`.
    pub at: SystemTime,
    pub height: u64,
    pub estimated_height: u64,
    pub peers: u32,
    pub mempool_transactions: u64,
    pub verification_progress: f64,
}

impl Sample {
    pub fn from_stats(stats: &NodeStats) -> Self {
        Sample {
            at: stats.updated_at,
            height: stats.height,
            estimated_height: stats.estimated_height,
            peers: stats.peers,
            mempool_transactions: stats.mempool_transactions,
            verification_progress: stats.verification_progress,
        }
    }

    /// Blocks between the verified height and zebrad's estimate of the tip.
    pub fn remaining(&self) -> u64 {
        self.estimated_height.saturating_sub(self.height)
    }

    /// Synced: [`launcher_types::at_tip`].
    pub fn at_tip(&self) -> bool {
        launcher_types::at_tip(
            self.height,
            self.estimated_height,
            self.verification_progress,
        )
    }

    /// A counted field's value, for deltas and charts.
    pub fn get(&self, field: Field) -> u64 {
        match field {
            Field::Height => self.height,
            Field::Peers => u64::from(self.peers),
            Field::Mempool => self.mempool_transactions,
        }
    }
}

/// The counted fields of a [`Sample`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Height,
    Peers,
    Mempool,
}

/// A peer list's counts of connected peers by direction, and when the list was asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PeerSplit {
    inbound: u32,
    outbound: u32,
    at: SystemTime,
}

/// Whether zebrad is connected to a listed peer: one without a state, or in a connected one.
/// A peer the node merely knows (`failed`, pending) is not a connection.
pub fn is_connected(peer: &PeerInfo) -> bool {
    peer.state.as_deref().is_none_or(|state| {
        state.eq_ignore_ascii_case("connected") || state.eq_ignore_ascii_case("responded")
    })
}

/// The connected peers of a list ([`is_connected`]) by direction: `(inbound, outbound)`.
pub fn peer_split(peers: &[PeerInfo]) -> (u32, u32) {
    peers.iter().filter(|peer| is_connected(peer)).fold(
        (0u32, 0u32),
        |(inbound, outbound), peer| {
            if peer.inbound {
                (inbound.saturating_add(1), outbound)
            } else {
                (inbound, outbound.saturating_add(1))
            }
        },
    )
}

/// The samples kept since the launcher opened, oldest first, and the peer lists asked for since.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StatsHistory {
    samples: Vec<Sample>,
    /// The chain the samples are of ([`NodeStats::chain`]).
    chain: String,
    /// The peer lists' counts, oldest first ([`StatsHistory::record_peers`]).
    peer_lists: Vec<PeerSplit>,
}

impl StatsHistory {
    /// Records a published statistics value. A value with the newest sample's time replaces it:
    /// the monitor publishes the answers of `getinfo` and `getmempoolinfo` with the time of the
    /// tip they followed, so the peers and the mempool of that round come that way, and a
    /// repeat replaces the sample with itself. An older time means the wall clock stepped back: every sample kept was
    /// taken before it, however it is dated, and how long before is not known, so the history
    /// starts again from it and no rate, delta or change spans the step. A value of another
    /// chain, from a node moved to another network, starts it again too: the heights of two
    /// chains do not compare. Past [`MAX_SAMPLES`] the oldest go.
    pub fn push(&mut self, stats: &NodeStats) {
        let sample = Sample::from_stats(stats);
        if stats.chain != self.chain {
            self.samples.clear();
            self.chain.clone_from(&stats.chain);
        }
        match self.samples.last() {
            Some(newest) if newest.at == sample.at => {
                self.samples.pop();
            }
            Some(newest) if newest.at > sample.at => self.samples.clear(),
            _ => {}
        }
        self.samples.push(sample);
        if self.samples.len() > MAX_SAMPLES {
            let excess = self.samples.len() - MAX_SAMPLES;
            self.samples.drain(..excess);
        }
    }

    /// Records the counts by direction of a peer list asked for at `at`. A list for the newest
    /// list's time replaces it. The Dashboard has one ask out at a time, so an older time means
    /// the wall clock stepped back: the lists start again from it, as the samples do in
    /// [`StatsHistory::push`]. Past [`MAX_PEER_LISTS`] the oldest go.
    pub fn record_peers(&mut self, at: SystemTime, peers: &[PeerInfo]) {
        let (inbound, outbound) = peer_split(peers);
        let split = PeerSplit {
            inbound,
            outbound,
            at,
        };
        match self.peer_lists.last() {
            Some(newest) if newest.at == at => {
                self.peer_lists.pop();
            }
            Some(newest) if newest.at > at => self.peer_lists.clear(),
            _ => {}
        }
        self.peer_lists.push(split);
        if self.peer_lists.len() > MAX_PEER_LISTS {
            let excess = self.peer_lists.len() - MAX_PEER_LISTS;
            self.peer_lists.drain(..excess);
        }
    }

    /// The newest sample.
    pub fn latest(&self) -> Option<&Sample> {
        self.samples.last()
    }

    /// The newest numbers: the sample of the published `stats`, or the newest sample once
    /// zebrad stopped publishing (`None` stats).
    pub fn sample_for(&self, stats: Option<&NodeStats>) -> Option<Sample> {
        stats
            .map(Sample::from_stats)
            .or_else(|| self.latest().copied())
    }

    /// The oldest sample at or after `from` (the oldest of all for `None`).
    pub fn oldest_from(&self, from: Option<SystemTime>) -> Option<&Sample> {
        let start = from.map_or(0, |from| self.samples.partition_point(|s| s.at < from));
        self.samples.get(start)
    }

    /// The verified height at `at`, for a reading taken then: the newest sample's at or before
    /// it, else the oldest sample's, the nearest after it. `None` without a sample.
    pub fn height_at(&self, at: SystemTime) -> Option<u64> {
        let newer = self.samples.partition_point(|s| s.at <= at);
        self.samples[..newer]
            .last()
            .or_else(|| self.samples.first())
            .map(|sample| sample.height)
    }

    /// The samples from `now - span` on, oldest first; all of them for `None`.
    pub fn window(&self, span: Option<Duration>, now: SystemTime) -> &[Sample] {
        let Some(span) = span else {
            return &self.samples;
        };
        let Some(cutoff) = now.checked_sub(span) else {
            return &self.samples;
        };
        let start = self.samples.partition_point(|s| s.at < cutoff);
        &self.samples[start..]
    }

    /// The window's samples at or after `from`: this run's, for the run start; the whole
    /// window for `None`.
    pub fn window_from(
        &self,
        span: Option<Duration>,
        from: Option<SystemTime>,
        now: SystemTime,
    ) -> &[Sample] {
        let window = self.window(span, now);
        let start = from.map_or(0, |from| window.partition_point(|s| s.at < from));
        &window[start..]
    }

    /// Blocks verified per minute between the first and last sample of the window. `None`
    /// until the window spans [`MIN_RATE_SPAN`].
    pub fn block_rate(&self, span: Option<Duration>, now: SystemTime) -> Option<f64> {
        self.block_rate_from(span, None, now)
    }

    /// [`StatsHistory::block_rate`] over the window's samples at or after `from`: a run's
    /// pace, not diluted by the downtime before it, when `from` is the run start.
    pub fn block_rate_from(
        &self,
        span: Option<Duration>,
        from: Option<SystemTime>,
        now: SystemTime,
    ) -> Option<f64> {
        let window = self.window_from(span, from, now);
        rise_between(window.first()?, window.last()?, |sample| {
            sample.height as f64
        })
    }

    /// How long the newest sample's remaining blocks take at the rate they shrank over the
    /// window's samples at or after `from` that have an estimate of the tip (zebrad answers 0
    /// until its state has a block): the node's pace less the network's growth, since
    /// zebrad's estimate of the tip rises with the clock (a block per 25 s target spacing on
    /// Mainnet since NU7). `Some(ZERO)` at the tip; `None` while that rate is unknown, or not
    /// positive because the node is not catching up.
    pub fn eta_to_tip_from(
        &self,
        span: Option<Duration>,
        from: Option<SystemTime>,
        now: SystemTime,
    ) -> Option<Duration> {
        let newest = self.latest()?;
        if newest.at_tip() {
            return Some(Duration::ZERO);
        }
        // The estimate jumps from 0 to the network's tip at genesis: a shrink measured from
        // before it would be a rise of millions.
        let mut estimated = self
            .window_from(span, from, now)
            .iter()
            .filter(|sample| sample.estimated_height > 0);
        let first = estimated.next()?;
        let last = estimated.next_back().unwrap_or(first);
        let rate = -rise_between(first, last, |sample| sample.remaining() as f64)?;
        if rate <= 0.0 {
            return None;
        }
        let minutes = newest.remaining() as f64 / rate;
        Duration::try_from_secs_f64(minutes * 60.0).ok()
    }

    /// Newest minus oldest value of `field` in the window; `None` with fewer than two samples.
    pub fn delta(&self, field: Field, span: Option<Duration>, now: SystemTime) -> Option<i64> {
        let window = self.window(span, now);
        let (first, last) = (window.first()?, window.last()?);
        if window.len() < 2 {
            return None;
        }
        let first = i64::try_from(first.get(field)).unwrap_or(i64::MAX);
        let last = i64::try_from(last.get(field)).unwrap_or(i64::MAX);
        Some(last.saturating_sub(first))
    }

    /// When the height last went up: the `at` of the newest sample whose height exceeds its
    /// predecessor's (5 s resolution). `None` while no rise was seen.
    pub fn last_height_change_at(&self) -> Option<SystemTime> {
        self.samples
            .windows(2)
            .rev()
            .find(|pair| pair[1].height > pair[0].height)
            .map(|pair| pair[1].at)
    }

    /// When `field` last changed: the `at` of the newest sample whose value differs from its
    /// predecessor's. `None` while it never did.
    pub fn last_change_at(&self, field: Field) -> Option<SystemTime> {
        self.samples
            .windows(2)
            .rev()
            .find(|pair| pair[1].get(field) != pair[0].get(field))
            .map(|pair| pair[1].at)
    }

    /// Since when the peer count has been under `limit`: the `at` of the first sample of the
    /// trailing run with `peers < limit`, looking back no further than `from`. `None` when
    /// the newest sample has `limit` peers or more, or no sample is at or after `from`.
    pub fn low_peers_since(&self, limit: u32, from: Option<SystemTime>) -> Option<SystemTime> {
        let start = from.map_or(0, |from| self.samples.partition_point(|s| s.at < from));
        let run = &self.samples[start..];
        if run.last()?.peers >= limit {
            return None;
        }
        let first_low = run
            .iter()
            .rposition(|s| s.peers >= limit)
            .map_or(0, |index| index + 1);
        Some(run[first_low].at)
    }

    /// The peers by direction, `(inbound, outbound)`, at a time `at`: those of the newest peer
    /// list at or before it, at most [`PEER_LIST_REACH`] before; `None` when none is.
    pub fn peer_split_at(&self, at: SystemTime) -> Option<(u32, u32)> {
        let newer = self.peer_lists.partition_point(|list| list.at <= at);
        let list = self.peer_lists[..newer].last()?;
        at.duration_since(list.at)
            .is_ok_and(|age| age <= PEER_LIST_REACH)
            .then_some((list.inbound, list.outbound))
    }

    /// Whether the peer lists of the run that began at `from` (every list for `None`) show no
    /// inbound peer for `span` up to `now`. The lists must cover that time: the newest at most
    /// [`PEER_LIST_REACH`] before `now`, each at most that long after the one before it, back
    /// to one at or before `now - span`, and none of them with an inbound peer. One list, lists
    /// of a shorter time, or lists with a gap between them (the Dashboard was not shown, an ask
    /// failed) say nothing: inbound peers take minutes to find a node that just started, and
    /// come and go meanwhile.
    pub fn no_inbound_over(
        &self,
        span: Duration,
        from: Option<SystemTime>,
        now: SystemTime,
    ) -> bool {
        let Some(cutoff) = now.checked_sub(span) else {
            return false;
        };
        let start = from.map_or(0, |from| self.peer_lists.partition_point(|l| l.at < from));
        let end = self.peer_lists.partition_point(|l| l.at <= now);
        let Some(run) = self.peer_lists.get(start..end) else {
            return false;
        };
        let mut later = now;
        for list in run.iter().rev() {
            let gap = later.duration_since(list.at).unwrap_or(Duration::ZERO);
            if gap > PEER_LIST_REACH || list.inbound > 0 {
                return false;
            }
            if list.at <= cutoff {
                return true;
            }
            later = list.at;
        }
        false
    }
}

/// How much `value` rose per minute from `first` to `last`. `None` unless they span
/// [`MIN_RATE_SPAN`].
fn rise_between(first: &Sample, last: &Sample, value: fn(&Sample) -> f64) -> Option<f64> {
    let elapsed = last.at.duration_since(first.at).ok()?;
    if elapsed < MIN_RATE_SPAN {
        return None;
    }
    Some((value(last) - value(first)) / (elapsed.as_secs_f64() / 60.0))
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;

    const T0: SystemTime = UNIX_EPOCH;

    fn at(secs: u64) -> SystemTime {
        T0 + Duration::from_secs(secs)
    }

    fn stats(secs: u64, height: u64) -> NodeStats {
        NodeStats {
            best: None,
            height,
            estimated_height: 3_120_000,
            verification_progress: height as f64 / 3_120_000.0,
            peers: 8 + (secs % 3) as u32,
            mempool_transactions: secs,
            chain: "main".into(),
            zebrad_version: "7.0.0".into(),
            warning: None,
            ready: None,
            eos: None,
            updated_at: at(secs),
        }
    }

    fn with_peers(secs: u64, height: u64, peers: u32) -> NodeStats {
        NodeStats {
            peers,
            ..stats(secs, height)
        }
    }

    fn history(points: &[(u64, u64)]) -> StatsHistory {
        let mut history = StatsHistory::default();
        for &(secs, height) in points {
            history.push(&stats(secs, height));
        }
        history
    }

    fn peer(inbound: bool, state: Option<&str>) -> PeerInfo {
        PeerInfo {
            addr: "192.0.2.1:8233".into(),
            inbound,
            user_agent: None,
            protocol_version: None,
            state: state.map(str::to_owned),
            last_seen: None,
            ping_secs: None,
        }
    }

    /// `n` connected outbound peers.
    fn outbound(n: usize) -> Vec<PeerInfo> {
        (0..n).map(|_| peer(false, None)).collect()
    }

    #[test]
    fn push_dedups_repeats_and_keeps_order() {
        let mut history = history(&[(0, 100), (5, 110), (10, 120)]);
        // The same event delivered twice.
        history.push(&stats(10, 120));
        assert_eq!(history.window(None, at(10)).len(), 3);
        assert_eq!(history.latest().unwrap().height, 120);
        // An older sample: the clock stepped back. The history starts again from it.
        history.push(&stats(5, 111));
        let heights: Vec<_> = history
            .window(None, at(10))
            .iter()
            .map(|s| (s.at, s.height))
            .collect();
        assert_eq!(heights, vec![(at(5), 111)]);
        assert_eq!(history.oldest_from(None).map(|s| s.height), Some(111));
        assert_eq!(
            history.oldest_from(Some(at(3))).map(|s| s.height),
            Some(111)
        );
        assert_eq!(history.oldest_from(Some(at(6))), None);
    }

    /// A node that Settings > Network moved from Mainnet near the tip to Testnet syncs another
    /// chain from genesis: its samples start again, so the Height delta and the block rate
    /// count only Testnet's blocks, not from Mainnet's height ("-3,100,000 in the last hour",
    /// bugs-sweep-2 T4).
    #[test]
    fn a_sample_of_another_chain_starts_the_history_again() {
        let mut history = history(&[(0, 3_150_000), (600, 3_150_050)]);
        for (secs, height) in [(900, 10_000), (1_200, 12_000)] {
            history.push(&NodeStats {
                chain: "test".into(),
                ..stats(secs, height)
            });
        }
        let (hour, now) = (Some(Duration::from_secs(3_600)), at(1_200));
        assert_eq!(history.window(hour, now).len(), 2);
        assert_eq!(history.delta(Field::Height, hour, now), Some(2_000));
        assert_eq!(history.block_rate(hour, now), Some(400.0));
    }

    /// M3 review: the monitor's `getinfo` and `getmempoolinfo` tiers publish their answers with
    /// the time of the tip they followed, and a value with the newest sample's time was dropped
    /// as a repeat. A tick built between the tip's answer and theirs filed the round's old peer
    /// and mempool counts, and the tiles, which prefer the filed sample of the published time,
    /// kept them until the next tip. The value now replaces the sample of its time.
    #[test]
    fn a_later_answer_of_the_tips_round_replaces_its_sample() {
        let mut history = history(&[(0, 100), (10, 110)]);
        // The tip answered first, with the peers and mempool of the round before.
        let tip = NodeStats {
            peers: 8,
            mempool_transactions: 3,
            ..stats(20, 120)
        };
        history.push(&tip);
        // `getinfo` and `getmempoolinfo` answer milliseconds later, with the tip's time.
        let round = NodeStats {
            peers: 12,
            mempool_transactions: 7,
            ..tip.clone()
        };
        history.push(&round);
        let newest = history.latest().expect("a sample");
        assert_eq!(
            (newest.at, newest.peers, newest.mempool_transactions),
            (at(20), 12, 7)
        );
        assert_eq!(history.window(None, at(20)).len(), 3, "replaced, not added");
        let shown = history.sample_for(Some(&round)).expect("a sample");
        assert_eq!((shown.peers, shown.mempool_transactions), (12, 7));
    }

    /// Bugs-deferred row 18: the wall clock steps back 5 h, as on a dual-boot computer whose
    /// clock keeps local time. The samples after the step are dated before every kept one and
    /// were filed first: the newest sample stayed the one from before the step, and the last
    /// height change was 5 h in the future, so the stall rules could not fire for 5 h.
    #[test]
    fn a_backward_clock_step_keeps_the_newest_sample_latest() {
        let mut history = StatsHistory::default();
        for (secs, height) in (18_000..=18_060).step_by(5).zip(100..) {
            history.push(&stats(secs, height));
        }
        history.record_peers(at(18_060), &outbound(8));
        // The clock steps back 5 h.
        history.push(&stats(65, 113));
        assert_eq!(
            history.latest().map(|s| (s.at, s.height)),
            Some((at(65), 113))
        );
        assert!(
            history
                .last_height_change_at()
                .is_none_or(|change| change <= at(65)),
            "not in the future"
        );
        history.push(&stats(70, 114));
        let now = at(70);
        assert_eq!(history.latest().map(|s| s.height), Some(114));
        assert_eq!(history.last_height_change_at(), Some(now));
        let heights: Vec<_> = history.window(None, now).iter().map(|s| s.height).collect();
        assert_eq!(heights, [113, 114], "only the samples after the step");
        // The peer lists follow it too: the first list after the step drops the one before.
        assert_eq!(history.peer_split_at(at(18_060)), Some((0, 8)));
        history.record_peers(now, &[peer(true, None)]);
        assert_eq!(history.peer_split_at(at(18_060)), None);
        assert_eq!(history.peer_split_at(now), Some((1, 0)));

        // A short step: the sample dated 30 s was taken before the one dated 60 s, so more
        // than 10 s before the new one. No rate spans the step, until the samples after it
        // span MIN_RATE_SPAN.
        let mut short = self::history(&[(0, 100), (30, 130), (60, 190)]);
        short.push(&stats(40, 200));
        let now = at(40);
        let samples: Vec<_> = short
            .window(None, now)
            .iter()
            .map(|s| (s.at, s.height))
            .collect();
        assert_eq!(samples, [(at(40), 200)]);
        assert_eq!(short.block_rate(None, now), None);
        short.push(&stats(70, 230));
        let rate = short.block_rate(None, at(70)).unwrap();
        assert!((rate - 60.0).abs() < 1e-9, "30 blocks in 30 s: {rate}");
    }

    /// Review of bugs-deferred row 18's fix: a node syncs at 100 blocks a minute and the wall
    /// clock steps back 1 h. The samples kept that are dated before the new one were taken more
    /// than an hour before it, so the sync hero's rate over its 15 min window counted 1 h 15 min
    /// of blocks as 15 min, about 500 blocks a minute, and its ETA was 5 times too short; the
    /// Height delta over a range was inflated the same way. No rate or delta spans the step.
    #[test]
    fn no_rate_or_delta_spans_a_backward_step() {
        // Two hours at 100 blocks a minute: 10 blocks every 6 s.
        let mut history = StatsHistory::default();
        for (secs, height) in (0..=7200).step_by(6).zip((1_000_000..).step_by(10)) {
            history.push(&stats(secs, height));
        }
        let rate = history
            .block_rate(Some(HERO_RATE_WINDOW), at(7200))
            .unwrap();
        assert!((rate - 100.0).abs() < 1e-9, "{rate}");
        let top = history.latest().unwrap().height;
        let hour = Some(Duration::from_secs(3600));
        // The clock steps back 1 h; the node goes on at the same pace.
        let push_from = |history: &mut StatsHistory, from: u64, to: u64| {
            for secs in (from..=to).step_by(6) {
                history.push(&stats(secs, top + (secs - 3600) / 6 * 10));
            }
        };
        push_from(&mut history, 3606, 3606);
        let now = at(3606);
        assert_eq!(history.block_rate(Some(HERO_RATE_WINDOW), now), None);
        assert_eq!(
            history.eta_to_tip_from(Some(HERO_RATE_WINDOW), None, now),
            None
        );
        assert_eq!(history.delta(Field::Height, hour, now), None);
        // Until the samples after the step span MIN_RATE_SPAN.
        push_from(&mut history, 3612, 3630);
        assert_eq!(history.block_rate(Some(HERO_RATE_WINDOW), at(3630)), None);
        push_from(&mut history, 3636, 3636);
        let now = at(3636);
        let rate = history.block_rate(Some(HERO_RATE_WINDOW), now).unwrap();
        assert!((rate - 100.0).abs() < 1e-9, "{rate}");
        assert_eq!(history.delta(Field::Height, hour, now), Some(50));
        let remaining = history.latest().unwrap().remaining();
        let eta = history
            .eta_to_tip_from(Some(HERO_RATE_WINDOW), None, now)
            .unwrap();
        let expected = remaining as f64 * 60.0 / 100.0;
        assert!((eta.as_secs_f64() - expected).abs() < 1.0, "{eta:?}");
    }

    /// Review of bugs-deferred row 18's fix: the lists kept that are dated before the first one
    /// after a step back were asked for before the lists it dropped, so they joined the lists
    /// after it with no gap. Here the dropped lists had an inbound peer: the lists said 15
    /// minutes without one after only 10. The lists start again from the step.
    #[test]
    fn peer_lists_from_before_a_backward_step_do_not_count() {
        let mut history = StatsHistory::default();
        for secs in (0..=600).step_by(15) {
            let inbound = (450..=600).contains(&secs);
            history.record_peers(at(secs), &[peer(inbound, None)]);
        }
        // The clock steps back 5 min.
        for secs in (300..=900).step_by(15) {
            history.record_peers(at(secs), &outbound(8));
        }
        assert!(!history.no_inbound_over(NO_INBOUND, None, at(900)));
        for secs in (915..=1200).step_by(15) {
            history.record_peers(at(secs), &outbound(8));
        }
        assert!(history.no_inbound_over(NO_INBOUND, None, at(1200)));
    }

    #[test]
    fn height_at_is_the_newest_sample_up_to_the_time() {
        let history = history(&[(10, 100), (20, 110), (30, 120)]);
        assert_eq!(history.height_at(at(20)), Some(110), "a sample at the time");
        assert_eq!(history.height_at(at(29)), Some(110), "the one before");
        assert_eq!(history.height_at(at(90)), Some(120), "after the newest");
        // Before every sample, the nearest is the oldest.
        assert_eq!(history.height_at(at(0)), Some(100));
        assert_eq!(StatsHistory::default().height_at(at(20)), None);
    }

    #[test]
    fn cap_drops_the_oldest() {
        let mut history = StatsHistory::default();
        for i in 0..(MAX_SAMPLES as u64 + 10) {
            history.push(&stats(i * 5, i));
        }
        let all = history.window(None, at(0));
        assert_eq!(all.len(), MAX_SAMPLES);
        assert_eq!(all[0].height, 10);
        assert_eq!(all[MAX_SAMPLES - 1].height, MAX_SAMPLES as u64 + 9);
    }

    #[test]
    fn window_is_by_time() {
        let history = history(&[(0, 1), (60, 2), (120, 3), (180, 4)]);
        let now = at(200);
        assert_eq!(history.window(None, now).len(), 4);
        let recent = history.window(Some(Duration::from_secs(90)), now);
        assert_eq!(recent.len(), 2, "cutoff 110 keeps 120 and 180");
        assert_eq!(recent[0].height, 3);
        // A cutoff on a sample keeps that sample.
        assert_eq!(history.window(Some(Duration::from_secs(80)), now).len(), 2);
        assert!(history.window(Some(Duration::from_secs(5)), now).is_empty());
        // A span before the epoch means everything.
        assert_eq!(
            history
                .window(Some(Duration::from_secs(u64::MAX)), now)
                .len(),
            4
        );
    }

    #[test]
    fn rate_needs_thirty_seconds() {
        let now = at(100);
        assert_eq!(history(&[]).block_rate(None, now), None);
        assert_eq!(history(&[(0, 100)]).block_rate(None, now), None);
        assert_eq!(
            history(&[(0, 100), (25, 200)]).block_rate(None, now),
            None,
            "25 s is too short"
        );
        let rate = history(&[(0, 100), (30, 130), (60, 190)])
            .block_rate(None, now)
            .unwrap();
        assert!((rate - 90.0).abs() < 1e-9, "90 blocks in a minute: {rate}");
        // Only the window counts.
        let rate = history(&[(0, 0), (30, 1000), (60, 1030), (90, 1090)])
            .block_rate(Some(Duration::from_secs(60)), at(90))
            .unwrap();
        assert!((rate - 90.0).abs() < 1e-9, "{rate}");
        // The hero's window is shorter than the range control's longest and covers a short
        // history whole.
        assert_eq!(HERO_RATE_WINDOW, Duration::from_secs(900));
        let rate = history(&[(0, 100), (30, 130), (60, 190)])
            .block_rate(Some(HERO_RATE_WINDOW), now)
            .unwrap();
        assert!((rate - 90.0).abs() < 1e-9, "{rate}");
    }

    #[test]
    fn rate_from_a_run_start_skips_the_downtime() {
        // A minute at 100 blocks/min, five minutes down, then a minute at 3,000 blocks/min.
        let mut history = history(&[(0, 0), (30, 50), (60, 100)]);
        for (secs, height) in [(360, 100), (390, 1600), (420, 3100)] {
            history.push(&stats(secs, height));
        }
        let now = at(420);
        let span = Some(Duration::from_secs(900));
        let diluted = history.block_rate(span, now).unwrap();
        assert!((diluted - 3100.0 / 7.0).abs() < 1e-9, "{diluted}");
        let run = history.block_rate_from(span, Some(at(360)), now).unwrap();
        assert!((run - 3000.0).abs() < 1e-9, "{run}");
        assert_eq!(history.window_from(span, Some(at(360)), now).len(), 3);
        assert_eq!(history.window_from(span, None, now).len(), 6);
        // The span still bounds the window.
        assert_eq!(
            history
                .window_from(Some(Duration::from_secs(30)), Some(at(360)), now)
                .len(),
            2
        );
        // Too little of the run yet: no rate, rather than the earlier run's.
        assert_eq!(history.block_rate_from(span, Some(at(400)), now), None);
        // The ETA follows the run's rate.
        let eta = history.eta_to_tip_from(span, Some(at(360)), now).unwrap();
        let expected = (3_120_000.0 - 3100.0) / 3000.0 * 60.0;
        assert!((eta.as_secs_f64() - expected).abs() < 1.0, "{eta:?}");
        assert!(history.eta_to_tip_from(span, None, now).unwrap() > eta);
    }

    #[test]
    fn eta_from_rate_and_remaining() {
        let now = at(60);
        // 90 blocks in a minute, 3_120_000 - 190 remaining.
        let history = history(&[(0, 100), (30, 130), (60, 190)]);
        let eta = history.eta_to_tip_from(None, None, now).unwrap();
        let expected = (3_120_000.0 - 190.0) / 90.0 * 60.0;
        assert!((eta.as_secs_f64() - expected).abs() < 1.0, "{eta:?}");
        // Unknown rate, falling height.
        assert_eq!(
            history.eta_to_tip_from(Some(Duration::from_secs(10)), None, now),
            None
        );
        assert_eq!(
            StatsHistory::default().eta_to_tip_from(None, None, now),
            None
        );
        let falling = self::history(&[(0, 500), (60, 400)]);
        assert_eq!(falling.eta_to_tip_from(None, None, now), None);
        // At the tip the answer is zero whatever the rate.
        let mut synced = StatsHistory::default();
        synced.push(&stats(0, 3_119_999));
        assert_eq!(
            synced.eta_to_tip_from(None, None, now),
            Some(Duration::ZERO)
        );
    }

    /// bugs-sweep-4 V2: zebrad estimates the tip from the clock, a block per 25 s target
    /// spacing on Mainnet since NU7, so the blocks left close at the node's pace less the
    /// network's 2.4 blocks a minute. The ETA divided them by the node's pace alone: a node
    /// 1,000 blocks behind that verifies 2 blocks a minute falls further behind, yet read
    /// "about 8 h left", and at 10 blocks a minute the ETA was 24 % short.
    #[test]
    fn the_eta_counts_the_networks_growth() {
        let history = |blocks_a_minute: u64| {
            let mut history = StatsHistory::default();
            for secs in (0..=900).step_by(5) {
                let (height, estimated) = (
                    3_000_000 + secs * blocks_a_minute / 60,
                    3_001_000 + secs / 25,
                );
                history.push(&NodeStats {
                    estimated_height: estimated,
                    verification_progress: height as f64 / estimated as f64,
                    ..stats(secs, height)
                });
            }
            history
        };
        let now = at(900);
        let slow = history(2);
        assert_eq!(
            slow.eta_to_tip_from(Some(HERO_RATE_WINDOW), None, now),
            None,
            "1,006 left and growing"
        );
        // The pace shown stays the node's own.
        let rate = slow.block_rate(Some(HERO_RATE_WINDOW), now).unwrap();
        assert!((rate - 2.0).abs() < 1e-9, "{rate}");
        // 150 blocks verified and 36 more estimated: 886 left, closing at 7.6 a minute.
        let eta = history(10)
            .eta_to_tip_from(Some(HERO_RATE_WINDOW), None, now)
            .unwrap();
        let expected = 886.0 / 7.6 * 60.0;
        assert!((eta.as_secs_f64() - expected).abs() < 1.0, "{eta:?}");
    }

    /// A fresh node's first sync: before zebrad's state has a block it answers a height and an
    /// estimate of 0, and the estimate jumps to the network's tip at genesis. Measured from
    /// such a sample, the blocks left rose by millions, and a node verifying 3,000 blocks a
    /// minute read "not catching up" until that sample left the 15-minute window.
    #[test]
    fn the_eta_skips_the_samples_before_genesis() {
        let mut history = StatsHistory::default();
        for secs in (0..=300).step_by(5) {
            let (height, estimated) = if secs <= 20 {
                (0, 0)
            } else {
                ((secs - 25) * 50, 3_600_000 + secs / 25)
            };
            history.push(&NodeStats {
                estimated_height: estimated,
                verification_progress: if estimated == 0 {
                    0.0
                } else {
                    height as f64 / estimated as f64
                },
                ..stats(secs, height)
            });
        }
        // From genesis at 25 s: 13,750 blocks verified and 11 more estimated, 3,586,262 left,
        // closing at 2,997.6 a minute.
        let eta = history
            .eta_to_tip_from(Some(HERO_RATE_WINDOW), None, at(300))
            .expect("a node closing 2,997.6 blocks a minute has an ETA");
        let expected = 3_586_262.0 / 2_997.6 * 60.0;
        assert!((eta.as_secs_f64() - expected).abs() < 1.0, "{eta:?}");
    }

    #[test]
    fn at_tip_rule() {
        let sample = Sample::from_stats(&stats(0, 3_120_000));
        assert!(sample.at_tip());
        assert!(Sample::from_stats(&stats(0, 3_119_999)).at_tip());
        // Two blocks behind with a progress under 99.99 %: not there yet.
        let mut behind = stats(0, 3_119_998);
        behind.verification_progress = 0.99;
        assert!(!Sample::from_stats(&behind).at_tip());
        let mut nearly = stats(0, 3_119_000);
        nearly.verification_progress = 0.99995;
        assert!(Sample::from_stats(&nearly).at_tip());
        assert_eq!(Sample::from_stats(&stats(0, 3_119_000)).remaining(), 1000);
        assert_eq!(Sample::from_stats(&stats(0, 3_130_000)).remaining(), 0);
    }

    #[test]
    fn delta_is_newest_minus_oldest() {
        let history = history(&[(0, 100), (60, 130), (120, 190)]);
        let now = at(120);
        assert_eq!(history.delta(Field::Height, None, now), Some(90));
        assert_eq!(
            history.delta(Field::Height, Some(Duration::from_secs(60)), now),
            Some(60)
        );
        assert_eq!(
            history.delta(Field::Height, Some(Duration::from_secs(10)), now),
            None,
            "one sample is no delta"
        );
        assert_eq!(history.delta(Field::Mempool, None, now), Some(120));
        // Peers: 8 + secs % 3, so 8 then 8 then 8 here; make one differ.
        let mixed = self::history(&[(0, 1), (1, 1), (2, 1)]);
        assert_eq!(mixed.delta(Field::Peers, None, now), Some(2));
        assert_eq!(
            StatsHistory::default().delta(Field::Height, None, now),
            None
        );
    }

    #[test]
    fn behind_is_the_estimate_minus_the_height() {
        let sample = Sample::from_stats(&stats(0, 2_952_680));
        assert_eq!(sample.remaining(), 167_320);
        assert_eq!(Sample::from_stats(&stats(0, 3_130_000)).remaining(), 0);
    }

    #[test]
    fn last_height_change_is_the_newest_rise() {
        let now = at(100);
        assert_eq!(StatsHistory::default().last_height_change_at(), None);
        assert_eq!(history(&[(0, 100)]).last_height_change_at(), None);
        // Flat for the whole history: no rise.
        assert_eq!(
            history(&[(0, 100), (5, 100), (10, 100)]).last_height_change_at(),
            None
        );
        let rose = history(&[(0, 100), (5, 110), (10, 110), (15, 110)]);
        assert_eq!(rose.last_height_change_at(), Some(at(5)));
        // A fall is not a rise, a rise after it is.
        let fell = history(&[(0, 100), (5, 90), (10, 95), (15, 95)]);
        assert_eq!(fell.last_height_change_at(), Some(at(10)));
        // Any change counts for the general accessor.
        assert_eq!(fell.last_change_at(Field::Height), Some(at(10)));
        let mut peers_moved = fell.clone();
        peers_moved.push(&NodeStats {
            peers: 30,
            ..stats(20, 95)
        });
        assert_eq!(peers_moved.last_change_at(Field::Peers), Some(at(20)));
        assert_eq!(peers_moved.last_height_change_at(), Some(at(10)));
        let _ = now;
    }

    #[test]
    fn low_peers_since_the_trailing_run() {
        let mut history = StatsHistory::default();
        for (secs, peers) in [(0, 5), (5, 0), (10, 0), (15, 2), (20, 0), (25, 0), (30, 0)] {
            history.push(&with_peers(secs, 100, peers));
        }
        // No peers since the sample after the last one with peers.
        assert_eq!(history.low_peers_since(1, None), Some(at(20)));
        // Few peers (under 3) since the first sample after the one with 5.
        assert_eq!(history.low_peers_since(3, None), Some(at(5)));
        // Looking back no further than a run start.
        assert_eq!(history.low_peers_since(3, Some(at(12))), Some(at(15)));
        assert_eq!(history.low_peers_since(3, Some(at(22))), Some(at(25)));
        assert_eq!(history.low_peers_since(3, Some(at(31))), None, "no sample");
        // Peers are back: nothing low.
        history.push(&with_peers(35, 100, 4));
        assert_eq!(history.low_peers_since(1, None), None);
        assert_eq!(history.low_peers_since(3, None), None);
        assert_eq!(StatsHistory::default().low_peers_since(1, None), None);
        // Zero peers from the first sample on: since that sample.
        let never = {
            let mut h = StatsHistory::default();
            h.push(&with_peers(0, 1, 0));
            h.push(&with_peers(5, 1, 0));
            h
        };
        assert_eq!(never.low_peers_since(1, None), Some(at(0)));
    }

    #[test]
    fn peer_lists_split_the_times_they_reach() {
        let mut history = history(&[(0, 100), (10, 110)]);
        assert_eq!(history.peer_split_at(at(10)), None);
        let list = vec![
            peer(true, None),
            peer(false, None),
            peer(false, Some("connected")),
            peer(false, Some("failed")),
            peer(true, Some("Responded")),
        ];
        assert_eq!(peer_split(&list), (2, 2), "failed peers not counted");
        assert_eq!(peer_split(&[]), (0, 0));
        history.record_peers(at(12), &list);
        assert_eq!(history.peer_split_at(at(11)), None, "before the list");
        assert_eq!(history.peer_split_at(at(12)), Some((2, 2)));
        assert_eq!(history.peer_split_at(at(132)), Some((2, 2)));
        assert_eq!(history.peer_split_at(at(133)), None, "past PEER_LIST_REACH");
        // The published stats are the newest numbers; without them, the newest sample.
        history.push(&stats(20, 120));
        let newest = *history.latest().unwrap();
        assert_eq!(history.sample_for(Some(&stats(20, 120))), Some(newest));
        let unfiled = history.sample_for(Some(&stats(25, 121))).unwrap();
        assert_eq!(unfiled.height, 121);
        assert_eq!(history.sample_for(None), Some(newest));
        assert_eq!(StatsHistory::default().sample_for(None), None);

        // A newer list takes over from its own time on, and a list for a known time replaces
        // it.
        let mut history = StatsHistory::default();
        history.record_peers(at(55), &outbound(1));
        history.record_peers(at(65), &[peer(true, None)]);
        let splits =
            |history: &StatsHistory| [50, 60, 70].map(|secs| history.peer_split_at(at(secs)));
        assert_eq!(splits(&history), [None, Some((0, 1)), Some((1, 0))]);
        history.record_peers(at(65), &outbound(3));
        assert_eq!(splits(&history), [None, Some((0, 1)), Some((0, 3))]);
    }

    #[test]
    fn the_oldest_peer_lists_go_past_the_cap() {
        let mut history = StatsHistory::default();
        for i in 0..(MAX_PEER_LISTS as u64 + 10) {
            history.record_peers(at(i * 60), &outbound(8));
        }
        assert_eq!(history.peer_lists.len(), MAX_PEER_LISTS);
        assert_eq!(history.peer_lists[0].at, at(600));
        // Four hours of the Dashboard's asks every 60 s.
        let newest = history.peer_lists[MAX_PEER_LISTS - 1].at;
        assert_eq!(
            newest.duration_since(at(600)).ok(),
            Some(Duration::from_secs(14_340))
        );
    }

    /// The caption's "not reachable" rule: no inbound peer over 15 minutes.
    const NO_INBOUND: Duration = Duration::from_secs(15 * 60);

    /// Bugs-deferred row 19: a node restarted at the tip lists its outbound peers first, and
    /// inbound peers take minutes to come back. One list without them is no evidence that the
    /// P2P port is unreachable. Before, `no_inbound_over` said it was from that first list on.
    #[test]
    fn one_list_without_inbound_peers_is_not_unreachable() {
        let mut history = StatsHistory::default();
        history.push(&stats(0, 3_120_000));
        history.record_peers(at(0), &outbound(8));
        assert!(!history.no_inbound_over(NO_INBOUND, Some(at(0)), at(5)));
        assert!(!history.no_inbound_over(NO_INBOUND, None, at(5)));
        assert!(!StatsHistory::default().no_inbound_over(NO_INBOUND, None, at(5)));
    }

    /// Bugs-deferred row 19: the lists must cover the whole span, the Dashboard's asks every
    /// 60 s from the start of the run.
    #[test]
    fn lists_covering_fifteen_minutes_without_inbound_are_unreachable() {
        let from = Some(at(0));
        let mut history = StatsHistory::default();
        for secs in (0..=840).step_by(60) {
            history.push(&stats(secs, 3_120_000));
            history.record_peers(at(secs), &outbound(8));
        }
        assert!(!history.no_inbound_over(NO_INBOUND, from, at(899)));
        history.record_peers(at(900), &outbound(8));
        assert!(history.no_inbound_over(NO_INBOUND, from, at(900)));
        // A list with an inbound peer in the span says it is reachable, until the lists after
        // it cover the span again.
        history.record_peers(at(960), &[peer(true, None)]);
        assert!(!history.no_inbound_over(NO_INBOUND, from, at(960)));
        for secs in (1020..=1860).step_by(60) {
            history.record_peers(at(secs), &outbound(8));
        }
        assert!(!history.no_inbound_over(NO_INBOUND, from, at(1919)));
        assert!(history.no_inbound_over(NO_INBOUND, from, at(1920)));
        // Lists that stopped (the Dashboard is not shown) say nothing of the time since.
        assert!(history.no_inbound_over(NO_INBOUND, from, at(1980)));
        assert!(!history.no_inbound_over(NO_INBOUND, from, at(1981)));
        // A gap between lists is no evidence either: inbound peers may have come and gone.
        history.record_peers(at(3000), &outbound(8));
        assert!(!history.no_inbound_over(NO_INBOUND, from, at(3000)));
        // One failed ask leaves two intervals between lists, which still count; two failed
        // asks in a row do not.
        let skipping = |missing: &[u64]| {
            let mut history = StatsHistory::default();
            for secs in (0..=900).step_by(60).filter(|secs| !missing.contains(secs)) {
                history.record_peers(at(secs), &outbound(8));
            }
            history
        };
        assert!(skipping(&[420]).no_inbound_over(NO_INBOUND, from, at(900)));
        assert!(!skipping(&[420, 480]).no_inbound_over(NO_INBOUND, from, at(900)));
    }

    /// Review of bugs-deferred row 19's fix: two snapshots 20 minutes apart, the Dashboard
    /// shown for a minute each time, both without an inbound peer at that moment, are not 15
    /// minutes without one. Before, the older one "covered" the span and the caption said the
    /// P2P port was not reachable.
    #[test]
    fn two_snapshots_far_apart_are_not_fifteen_minutes_without_inbound() {
        let from = Some(at(0));
        let mut history = StatsHistory::default();
        for secs in (1200..=1260).step_by(60) {
            history.push(&stats(secs, 3_120_000));
            history.record_peers(at(secs), &outbound(8));
        }
        history.record_peers(at(2400), &outbound(8));
        assert!(!history.no_inbound_over(NO_INBOUND, from, at(2400)));
        assert!(!history.no_inbound_over(NO_INBOUND, from, at(2410)));
    }

    /// Bugs-deferred row 19: a node started again has no inbound peers yet, so the lists of the
    /// run before, however long without them, do not cover its first minutes.
    #[test]
    fn lists_from_an_earlier_run_do_not_count() {
        let mut history = StatsHistory::default();
        for secs in (0..=1200).step_by(60) {
            history.record_peers(at(secs), &outbound(8));
        }
        assert!(history.no_inbound_over(NO_INBOUND, Some(at(0)), at(1200)));
        // Restarted at 1210 s.
        let run = Some(at(1210));
        history.record_peers(at(1215), &outbound(8));
        assert!(!history.no_inbound_over(NO_INBOUND, run, at(1220)));
        assert!(
            history.no_inbound_over(NO_INBOUND, None, at(1220)),
            "every list counts without a run start"
        );
        for secs in (1275..=2115).step_by(60) {
            history.record_peers(at(secs), &outbound(8));
        }
        assert!(!history.no_inbound_over(NO_INBOUND, run, at(2114)));
        assert!(history.no_inbound_over(NO_INBOUND, run, at(2115)));
    }
}
