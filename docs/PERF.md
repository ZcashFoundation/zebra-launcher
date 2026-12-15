# Performance probing

Zeal compares how soon each of its synced nodes shows a new block, and how fast each answers
`getblock` for it, in the manner of [perf.zfnd.org](https://perf.zfnd.org/). This page
describes the probing (`crates/launcher-core/src/perf.rs`). The probing is built, but no
network is measured yet: the Alerts task, which publishes the plans, keeps `measure` off until
it turns the sightings into one record per block.

## What a node is asked

| Request | When | Why |
|---|---|---|
| `getbestblockheightandhash` | once a tick (1 s), for each probed node, on one grid that every node shares | Zebra and Zakura answer it from a `watch`, with no state read. A block's time on a node is the first tick at which the node shows it |
| `getblock <hash> 1` | once for each new block a node shows, beside the probes | the block's size, transaction count and parent (`size`, `nTx`, `previousblockhash`), and the call's round trip |
| `getblockchaininfo` | once after each new block's `getblock` ends, and at least every minute | the probes replace the monitor's 10 s tip poll: the node's statistics still change once per block |

A node that is not probed (one that is syncing, on a network not measured, or measured with
fewer than two synced nodes) gets the monitor's usual polls ([ARCHITECTURE.md](ARCHITECTURE.md#status-and-metrics))
and nothing else. A node that answers `-32601` has no `getbestblockheightandhash`: it is left
out of perf for its run, and its monitor goes back to its usual polls.

## The plan

Each network has a `PerfPlan`, which the Alerts task publishes in a `watch`, and it is the
only writer:

| Field | Meaning |
|---|---|
| `measure` | the network is measured |
| `tick` | the time between two probes of a node: 1 s |
| `epoch` | the start of the grid: one per Zeal, so every node is probed at the same instants |
| `probe` | the nodes probed, by id |

Every node's monitor follows its network's plan. While `measure` holds, the node is in
`probe` and it is `Running`, the monitor runs a prober for it; it stops the prober as soon as
any of these ends, and with the run.

## The prober

The prober waits for each tick of the grid (`interval_at(epoch + k·tick)`, with
`MissedTickBehavior::Skip`), sends one probe with a 5 s limit, and waits for its answer
before the next tick, so a node never has two probes in flight. A probe that takes longer
than a tick makes the next tick fire late, at once; the one after is on the grid again.

**Timed.** A probe's tick is a block's time on the node only if the probe is *timed*, which
takes all four of:

- the probe before it was at the previous tick (k−1), answered, and was itself sent and
  answered within the limits below;
- its round trip was 100 ms or less;
- it was sent within 50 ms of its tick;
- the wall-clock and monotonic gaps since that probe differ by less than 0.5 s (no suspend,
  no clock step).

So every timed sighting comes from two reads one tick apart, and the tick-quantized lag
between two nodes has the true mean. A late tick, a slow answer, a failed probe or a clock
jump makes that probe untimed, and the next one too.

**A new block.** When the hash differs from the last one the prober saw, it starts
`getblock <hash> 1` with a 5 s limit beside the probes, so a slow `getblock` never delays a
tick. A node has at most 2 in flight; a third new block in the meantime gets no `getblock`
(`Skipped`). When the call ends, the prober sends one `Sighting` to the Alerts task's queue
(256 entries, with `try_send`; a sighting that finds it full is dropped and counted) and marks
the block done in the node's `ProbeTip`.

`getblock`'s answer is checked: a size or transaction count over 2,000,000 (Zcash's largest
block, in bytes) or a parent that is not 64 hex digits fails the call, and the body is capped at
1 MiB as for every RPC answer.

| Type | Holds |
|---|---|
| `ProbeTip` (one `watch` per node, kept across its runs) | the last answer's tick, height and hash; whether its `getblock` is done; the failing probe's error; whether the node lacks the method; the counts of probes (answered, errors, timeouts, summed round trip) and of `getblock` errors, timeouts and skips since Zeal started |
| `Sighting` | the node, its run, the tick, the wall time, whether it is timed, the height and hash, the node's peer count (from its last `getinfo`), and the block's `BlockFacts` (size, transactions, parent, `getblock` round trip) or why there are none (`RpcFail`: error, timeout, skipped) |

The counts in `ProbeTip` change silently: its receivers are woken only by a new hash, a
finished `getblock`, a probe failing or answering again, a node without the method, or every
10 s.

## The monitor while a node is probed

The monitor stays the only writer of the node's statistics and RPC problem. It wakes on the
node's `ProbeTip` and:

- refreshes `NodeStats.updated_at` on each wake while probes answer, at least every 10 s, so a
  probed node is never stale;
- sets the RPC problem from a failing probe, and clears it on the next answer;
- asks `getblockchaininfo` once each new block's `getblock` ended, after it and not beside it,
  and at least every minute.

## Cost

Per probed node, about 60 probes a minute, which read a `watch` in the node, one `getblock` per
block, and `getblockchaininfo` once per block instead of 6 times a minute. A prober wakes about
twice a second (its timer and its answer). Nothing is written to disk.

## Testing

`tests/perf.rs` runs probers on tokio's paused clock against a scripted node: three probers
on one grid, a 2.5 s stall, one probe in flight, a 4 s `getblock` beside the ticks with a
third new block skipped, and each way a probe becomes untimed. It also runs a node's monitor
against fake-zebrad, whose chain can be put on a shared schedule with lags, jitter, skipped
heights and block sizes, and slowed (`FAKE_ZEBRAD_RPC_DELAY_MS`,
`FAKE_ZEBRAD_GETBLOCK_DELAY_MS`; [DEVELOPMENT.md](DEVELOPMENT.md#run-the-app)).
