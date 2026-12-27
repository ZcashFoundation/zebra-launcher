# Performance probing

Zeal compares how soon each of its synced nodes shows a new block, and how fast each answers
`getblock` for it, in the manner of [perf.zfnd.org](https://perf.zfnd.org/). This page
describes the probing (`crates/launcher-core/src/perf.rs`), the probe sets and plans the
Alerts task keeps, and the records it makes of what the probers see, one per block
(`perf/tracker.rs`), which the Recorder stores for the 7 days the statistics read, the
statistics over them
(`crates/launcher-types/src/perf/stats.rs`, which the UI's mock uses too), and the figures the status document and the digest show, with the
Compare page (`perf/summary.rs`).
Measuring is on by default: the settings' `perf.enabled` turns it off (`[perf]` in
[zeal-headless](HEADLESS.md#config); on the desktop and for a website admin, Zeal settings' "Measure block arrival").

## What a node is asked

| Request | When | Why |
|---|---|---|
| `getbestblockheightandhash` | once a tick (1 s), for each probed node, on one grid that every node shares; less often after failed probes ([The prober](#the-prober), "Failures") | Zebra and Zakura answer it from a `watch`, with no state read. A block's time on a node is the first tick at which the node shows it |
| `getblock <hash> 1` | once for each new block a node shows, beside the probes | the block's size, transaction count and parent (`size`, `nTx`, `previousblockhash`), and the call's round trip |
| `getblockchaininfo` | while the probes answer, once after each new block's `getblock` ends, and at least every minute; while they fail, every 10 s | answering probes replace the monitor's 10 s tip poll: the node's statistics still change once per block |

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
| `probe` | the nodes probed, by id |

Both networks share one `Grid`, fixed while Zeal runs, which every node's monitor and the
Alerts task get with the link: its `tick`, the time between two probes of a node (1 s), and its
`epoch`, the grid's start, so every node is probed at the same instants.

Every node's monitor follows its network's plan. While `measure` holds, the node is in
`probe` and it is `Running`, the monitor runs a prober for it; it stops the prober as soon as
any of these ends, and with the run.

`measure` holds while measuring is on and the network's probe set has 2 nodes or more: one
node has nothing to be compared with.

## The probe set

The Alerts task keeps one probe set per network and steps it on each of its 10 s ticks, on
what the rules see of the nodes:

- **Enter** after 2 good ticks in a row: the node is `Running`, ready (`/ready` answers 200,
  or without a health port its tip is at the network's estimate), and its height is at most
  2 below the network's top, the highest fresh tip of its `Running` nodes.
- **Leave** at once when it leaves `Running` or a new run starts, and after 3 bad ticks in a
  row: not ready, its statistics stale, or more than 6 blocks below the top.

So a syncing node never enters, gets no probe and no `getblock`, and keeps the monitor's usual
polls. Each member keeps the tick of the grid it entered at, which its warm-up counts from.

A network is measured, and its members probed, once two members have
`getbestblockheightandhash` (a node that answers it `-32601` does not count). A member whose
probes tell nothing, one without the method or whose probes failed 6 times in a row, is left
out of the records and of the nodes whose blocks the figures share; one whose probes keep
failing is still probed, and counts again once they answer. A new run forgets an earlier run's
probe failures.

## The prober

The prober waits for each tick of the grid (`interval_at(epoch + k·tick)`, with
`MissedTickBehavior::Skip`), sends one probe with a 5 s limit, and waits for its answer
before the next tick, so a node never has two probes in flight. A probe that takes longer
than a tick makes the next tick fire late, at once; the one after is on the grid again.

**Timed.** A probe's tick is a block's time on the node only if the probe is *timed*, which
takes all four of:

- the probe before it was at the previous tick (k−1), answered, was sent within 50 ms of its
  tick and took 100 ms or less;
- its round trip was 100 ms or less;
- it was sent within 50 ms of its tick;
- the wall-clock and monotonic gaps since that probe differ by less than 0.5 s (no suspend,
  no clock step).

So every timed sighting comes from two reads one tick apart, and the tick-quantized lag
between two nodes has the true mean. A late tick or a slow answer makes that probe untimed,
and the next one too; a failed probe leaves the next one untimed. A clock jump makes only
the probe that sees it untimed: the clock check is not asked of the probe before.

**A new block.** When the hash differs from the last one the prober saw, it starts
`getblock <hash> 1` with a 5 s limit beside the probes, so a slow `getblock` never delays a
tick. A node has at most 2 in flight; a third new block in the meantime gets no `getblock`
(`Skipped`). When the call ends, the prober sends one `Sighting` to the Alerts task's queue
(256 entries, with `try_send`; a sighting that finds it full is dropped and counted) and marks
the block done in the node's `ProbeTip`.

**The answer's hash.** zebrad (7.0.0 to 8.0.0 at least) and Zakura 1.10.0 send
`getbestblockheightandhash`'s `hash` as a JSON array of 32 numbers: Zebra's answer holds a
`block::Hash(pub [u8; 32])`, which serde writes as its bytes, in the hash's internal
(serialized) order, the reverse of the display order of `getblockhash`'s and `getblock`'s hex.
`{"height":5,"hash":[65,30,253,…,2,49]}` is the block `getblockhash 5` names
`31020261…35fd1e41`. The prober reverses the numbers into that display order, so a probe's
hash, `getblock`'s and its parent's are compared as one, and it reads 64 hex digits in display
order too. Anything else fails the probe: a number over 255, fewer than 32 numbers, or a 33rd,
at which the reading stops. `tests/fixtures` keeps a real zebrad 8.0.0's answers.

`getblock`'s answer is checked: a size or transaction count over 2,000,000 (Zcash's largest
block, in bytes) or a parent that is not 64 hex digits fails the call, and the body is capped at
1 MiB as for every RPC answer.

**Failures.** A probe that fails, by an error other than `-32601`, a timeout or an answer
Zeal cannot read, makes the prober wait: after the nth failure in a row, the next probe is 2^n
ticks after the failed probe's tick, at most 64 ticks, or, if that probe ran past its tick (as a
5 s timeout does), 2^n − 1 ticks after the first tick after it ended. One answer starts the
count again. So on the 1 s grid a node whose probes keep failing quickly is probed at 0, 2, 6,
14, 30 and 62 s, then every 64 s: 5 probes in the first minute, then about one a minute, beside the
monitor's usual polls ([The monitor while a node is probed](#the-monitor-while-a-node-is-probed)).
A failure leaves the next probe untimed, and a skipped tick the one after it too.

| Type | Holds |
|---|---|
| `ProbeTip` (one `watch` per node, kept across its runs) | the last answer's hash; whether its `getblock` is done; the failing probe's error (its kind, its text as printable ASCII cut to 200 characters, and how many probes failed in a row) and whether the node lacks the method, both cleared by each new prober, as they held for an earlier run; the counts of probes (answered, errors, timeouts, summed round trip) since Zeal started |
| `Sighting` | the node, its run, the tick, the wall time, whether it is timed, the height and hash, and the block's `BlockFacts` (size, transactions, parent, `getblock` round trip) or why there are none (`RpcFail`: error, timeout, skipped) |

The counts in `ProbeTip` change silently: its receivers are woken only by a new hash, a
finished `getblock`, a probe failing or answering again, the probes' 6th failure in a row (from
which they wait 64 ticks), a node without the method, or every 10 s.

## The monitor while a node is probed

The monitor stays the only writer of the node's statistics and RPC problem. It wakes on the
node's `ProbeTip`, and while the probes answer it:

- refreshes `NodeStats.updated_at` on each wake, at least every 10 s, so a probed node is never
  stale;
- clears the RPC problem on each answer, as an answer of the tip does;
- asks `getblockchaininfo` once each new block's `getblock` ended, after it and not beside it,
  and at least every minute.

A probe that fails, other than with `-32601`, changes nothing the monitor publishes: not the
statistics, not their `updated_at`, not the RPC problem. From a new prober's start until its
first answer, and from a failed probe until the next answer, the monitor polls the tip on its
usual cadence (every 10 s), whose answers keep the statistics fresh and whose failures are the
RPC problem, as for a node that is not probed. The first answer of a run that Zeal cannot read
(an invalid or oversized answer) is logged at `warn`, with what was wrong, and so, once per run,
is the probes' 6th failure in a row, whatever the failure (an error code other than `-32601`,
an HTTP status, an empty answer, a timeout), when they have backed off to about one a minute:
such a node is in no record and no figure, so its probe counts are shown nowhere. Other
failures, and those again, are logged at `debug`. So a node whose probes keep failing gets the
monitor's usual 12 requests a minute and the backed-off probes ([The prober](#the-prober),
"Failures"): about 17 in its first minute and 13 after, well under the about 68 a minute of a
probed node ([Cost](#cost)).

In M6's run on Testnet (2026-12) every probe of zebrad 8.0.0 and Zakura 1.10.0 failed, as Zeal
read the answer's hash as hex only. The failures were the RPC problem, and the tip, polled once
a minute while probed, no longer kept the statistics fresh: they went stale within each minute,
every 1-minute row lost `rd`, chain agreement fell back to `checking`, and no record was made.

## Records

On each tick the Alerts task gives the tracker the sightings that came, the members of each
network measured (the node, its run, the tick it entered, its build, whether it mines, its
peers' median ping time from [PeerWatch](PEERS.md#alerts), its peer count from its last
`getinfo`), the nodes `Running` outside their
probe set with their run, the networks whose herd reports a chain split, and the computer's
busy cores over the last minute (the Recorder's rows of it; none when a row has no CPU
figure, as on Windows with more than one processor group). The tracker is pure, so each rule
below is a test with fake ticks.

| Step | Rule |
|---|---|
| Settle | Sightings are handled once their tick is 15 s old, in (tick, node) order, since a `getblock` of up to 5 s can reorder them. A `getblock`'s parent is kept as it arrives: 200 blocks per network |
| Key | A record is a network and a block hash. Nodes are compared only with nodes of their network |
| Credit walk | A node's sighting of tip T credits it, from T back along the parents, with each open record it was not credited for, and opens a record for a block above its last tip that has none. It stops at a record it was credited for, at a block at or below its last tip with no open record, or where a parent is missing. A block above its last tip takes the sighting's tick and timing, so a jump from h to h+3 credits all three; one at or below it came through a reorg and is untimed, so the winner of a block race is credited and its node is not missing. A node's first sighting of a run, or since it came back into its set, credits its tip alone |
| Eligible | A record's nodes are decided when it opens: the network's members in their set for the warm-up (10 min, from each start), whose tip, with the sightings of that tick, is at the record's height − 1 or above; a node further behind is catching up. A node leaves the records it was not credited for when it restarts or stops, or while its set is not measured, since it is no longer probed. One that leaves its set in its run (not ready, statistics stale, or too far behind) stays in them, and they finalize from its last tip: a node that stalls is **missing** |
| `t0` and lag | `t0` is the first timed sighting among the eligible nodes, and the record's `at` is its wall time. A node's lag is (its tick − `t0`'s) × the tick, set only when both are timed: an untimed sighting never sets `t0`. A Testnet node whose `zebrad.toml` sets `mining.miner_address` shows its own blocks at once: it never sets `t0` and gets no lag |
| Finalize | Once every eligible node is credited, no sooner than 15 s after `t0` (or after the record's first sighting without one); otherwise 10 min after it, when a record that the highest eligible tip has another block for at its height is **stale**, and the nodes that did not show it are left out. Otherwise a node not credited showed it **untimed** when its chain reaches it or breaks off before it (a sighting lost to a full queue), and **missed** it when its chain has another block there or its tip is below |
| Split | A record open while the herd reports a split on its network is flagged `split` |
| Context | A node's peer count (from its last `getinfo`) at the Alerts tick that handles its sighting, its peers' median ping and its build; the record's size and transactions from the first `getblock` answer, and the busy cores when it opened |

Records still open when Zeal quits are dropped, as are those with no eligible node. At most
200 records per network are open.

## Storage

The Recorder appends each record, a JSON line, to `<data>/zeal/perf/<network>-YYYY-MM-DD.jsonl`
(the UTC day of its `at`) with its rows' buffered flush, every 5 minutes and at exit; a write
that fails drops those records with a warning, so a retry never writes one twice. Every 10
minutes it deletes the files over 7 days old (`summary::KEEP_MS`, the window the statistics
read), and the files kept count against the history's
1 GiB cap ([RESOURCES.md](RESOURCES.md#history-on-disk)). A torn last line is skipped on read.
`RecorderHandle::perf_blocks` reads a network's records from a time on, the records not
written yet included; the Alerts task reads the last 7 days of each network with it when it
starts ([Figures](#figures)). No address is stored: nodes are named by id.

```json
{"h":3551204,"id":"0000…","at":1765195210123,"sz":1500,"tx":2,"t":1000,"bc":1.4,
 "n":{"node-a":{"o":"seen","l":240,"g":{"ms":1.9},"pc":8,"rt":41,"b":"3f2a1b9c4d5e6f70"},
      "node-b":{"o":"seen","l":0,"g":{"ms":1.6},"pc":7,"rt":38,"b":"9a0e…"}}}
```

`f` is `stale` or `split` when set; `o` is `seen`, `untimed` or `missing`; `g` is `{"ms":…}`,
`"error"`, `"timeout"` or `"skipped"`.

## Statistics

`launcher_types::perf::stats` ports perf.zfnd.org's statistics from zebra-perf-stats' `dashboard.py` and
`report.py` (at 37662c3e38, the code behind the live page), and adds two for the arrival lag.
They are pure functions over plain values.

| Function | Gives |
|---|---|
| `median`, `mean` | Python's `statistics.median` (the mean of the two middle values when n is even) and `fmean` |
| `percentile` | linear interpolation between the closest ranks (Hyndman-Fan type 7) |
| `hsm` | the half-sample mode: the densest half of the sorted values (the first on ties) is kept until 3 or fewer remain; of 3, the mean of the closer pair, or the middle value on a tie |
| `distribution` | n, mean, median, mode (`hsm`), and the 95th and 99th percentiles from 100 values on |
| `rolling_medians`, `rolling_means` | over one node's points ordered by time, the statistic of the last 15. A gap over 10 minutes (600,000 ms) adds a break row and clears the window |
| `paired` | a comparator against the baseline, over the blocks both have a value for: the median of comparator / baseline over the blocks whose baseline is not 0 (`n`), and the median of comparator − baseline over all of them (`saving_n`). It is not a ratio of medians |
| `comparison_text`, `ratio_text`, `saving_text` | perf.zfnd.org's words: "N× faster" from 1.1, "N× slower" to 1/1.1, "Within 10%" between, and "Slower (zero comparator latency)" at 0; a ratio with 2 decimals from 1 to under 10, and as Python's `.3g` otherwise (10 → "10", 1000 → "1e+03"), which Rust lacks and Zeal writes by hand; "Saves" or "Adds" so many ms per block, or "< 0.05 ms" below that |
| `size_bin`, `tx_bin` | `<20 kB` (under 20,000 B), `20–300 kB` (to 300,000 B) and `>300 kB`; by `nTx`: coinbase only, 2–10, 11–100 and over 100 |
| `mean_diff` (Zeal's) | the mean of a pair's lag differences with its 95 % interval, mean ∓ 1.96 · s / √n, where s is the sample standard deviation |
| `lag_shares` (Zeal's) | the shares of a node's lags at 0, 1, 2, and 3 or more ticks |

`crates/launcher-core/tests/fixtures/perf-golden.json` holds 3,000 seeded blocks for a baseline
and a comparator, with sizes and transaction counts in every bin and on each bin's edges,
lognormal round trips, a few zero baseline times and gaps around the break, and what
zebra-perf-stats' own functions give for them: each node's distribution and the paired figures,
over all blocks and per bin, the rolling medians, and the three texts over sweeps of values.
`scripts/perf-golden.py <path to dashboard.py>` wrote it once, seeded, so a rerun writes the
same file. The tests match it to 1e-9, and the texts exactly.

## Figures

The Alerts task keeps each network's records of the last 7 days in memory (`summary::Store`),
compact: per record its height, time, size, transactions, tick, busy cores and flag, and per
node its outcome, lag, `getblock`, peer count and build, the node named by its place in a table
of ids. There is no hash: nothing shown needs one. A record's `seq` is its place
among the records kept since the task started, and the oldest are dropped first, so a record
keeps its `seq`. The task loads them from the Recorder when it starts, and adds each record it
finalizes. Only then, or when what the figures are summed with changes (a node, its build,
which a start knows only once the binary is hashed, the baseline set, the probe set, or whether
it is measured), does it sum them again (`Store::refresh`), into the figures the status
document reads and the network's [Compare page](#the-compare-page) (`PerfPages`).

| Rule | Detail |
|---|---|
| Window | The 24 h up to the newest record. The 7 days are for the Compare page's tables |
| Baseline | The settings' `perf.baseline` for the network when it names one of its nodes, figures or not; else its first zebrad node in the list with figures (records of the build it runs in the window), else its first node with figures: a syncing or halted zebrad listed first is passed over. Every other node is compared with it |
| Nodes shown | The network's nodes now, each with the records of the build it runs now: its figures restart at a new build, as perf.zfnd.org's history restarts at a release. A node not spawned since Zeal started, whose build is not known yet, is shown with the build of its newest record, so a stopped baseline stays one across a restart. A node with no such record is not shown |
| Stale and split | Counted, and left out of every other figure |
| Block sets | `getblock` distributions, and the medians of the tables by size and by transactions: the blocks every node measured now (the probe set) has a time for (`common_n`, and a row's `n`); a node shown but not measured now (stopped, halted or behind) uses its own. Lags: each node's own. A comparison: the blocks both nodes have a value for |
| Probe health | Every 10 minutes the task takes each node's probe counts (`ProbeTip`) into a ring of 144: a node's probes are those of the last 24 h, or since Zeal started |

Each network's `perf` block in the status document ([ALERTS.md](ALERTS.md#status-document)):

| Field | Holds |
|---|---|
| `measuring`, `tick_ms`, `baseline` | whether the network is measured now, the grid's tick, and the baseline |
| `seq` | the records kept since the task started: a new one changes it |
| `blocks`, `common_n`, `window` | the records in the window, the common block set, and the window in Unix seconds |
| `busy_cores_median`, `stale`, `split`, `dropped` | the computer's median busy cores; the stale and split records; the sightings lost to a full queue since Zeal started |
| `min_n` | the blocks a lag difference needs to be shown (100) |
| `nodes.<id>` | `mines` (a Testnet node whose run mines: it gets no lag, so its arrival is never compared); `seen`, `untimed`, `missing`; `peers_median`; `lag` (`n`, `mean_ms`, `shares` at 0, 1, 2 and 3 or more ticks); `getblock_ms` (`n`, `mean`, `median`, `mode`, `p95`, `p99`); `getblock_fail` (`errors`, `timeouts`, `skipped`); `probes` (`ok`, `errors`, `timeouts`, `mean_rtt_ms`, over the last 24 h, or since its counts started again: a node removed and added again under its id starts at 0) |
| `comparisons.<id>` | `lag_diff_ms`: the comparator's lag less the baseline's (`n`, `mean`, `lo`, `hi`, the 95 % interval); `getblock`: `ratio`, `n`, `saving_ms`, `saving_n` (`paired`) |

The subject is always the baseline. The digest's line for a network reads, for each
comparator, "{d} ms sooner (or later) on average (95 % interval lo–hi ms, n blocks)", "No clear
difference (lo to hi ms, n blocks)" when the interval spans 0, or "Needs 100 blocks (n so
far)", or "mines: arrival not compared" when the comparator or the baseline mines, then
`comparison_text` of the `getblock` ratio ([ALERTS.md](ALERTS.md#digest)).

## The Compare page

With the figures the task builds each network's page (`PerfView`), and publishes both
networks' in a `watch` (`PerfPages`, which `Zeal` holds as `perf`). The `get_perf_view(network,
since)` command, which the desktop's page and the website poll while the page is shown, borrows
it and clones the page, keeping only the chart points whose `seq` is above `since`. It answers
`null` while the network has no record, and at most 720 points with the rest.

A client keeps the points it has, asks with `since` set to the highest `seq` among them, and
memoizes the page on `rev` and `summary.seq`. `rev` starts from the wall clock in ms at each
start of the task, and changes whenever the page changes other than by a new record: a node
added or removed, a node's build (whose old values the points then leave out), the baseline, the
probe set, whether the network is measured, or a point pruned (only while fewer than 720 are
kept). When `rev` changes, the client drops its points and asks again with no `since`. A point
is sent once, with its trends as they stood then.

| Field | Holds |
|---|---|
| `rev` | the page's revision, as above |
| `summary` | the status document's `perf` block of the network |
| `headline.<id>` | each comparator against the baseline in the digest's words: `arrival` (as the digest's line), `getblock` (`comparison_text` of the ratio) and `saving` (`saving_text`, then "(median of n blocks)") |
| `ids` | the network's nodes now, zebrad first, in the order of each point's `nodes` |
| `points` | the newest 720 records not flagged, ordered by `at` (about 5 h at 25 s blocks): `seq`, `at_ms`, `height`, and `nodes`, one entry per id: `null` where the node has neither a lag nor a `getblock` time, else four values in ms to 0.01 (`null` where none): its lag, the rolling mean of its lags, its `getblock` time and the rolling median of its `getblock` times (`rolling_means`, `rolling_medians` over its values among these points; a gap over 10 minutes starts a trend again) |
| `by_size`, `by_tx` | over the 7 days kept, not flagged: "All sizes" and each size bin, and each transactions bin, leaving out a bin without a block. They are built again once at least 1 % of the records kept are new since they were (about every 100 minutes once the store spans the week), or when `rev` changes. Each row has its blocks every node measured now has a `getblock` time for (`n`, which may be 0); per node its median `getblock` time over them (a node not measured now, over its own) and its mean lag over its own (`nodes.<id>`, in that order); per comparator `comparison_text` of the `getblock` ratio and the mean lag difference (`comparisons.<id>`, in that order) over the row's blocks both have a value for |
| `latest` | the newest 10 records by `at`, newest first, flagged ones too: `height`, `size`, `flag` (`stale`, `split`), and each node's outcome, lag and `getblock` (`nodes.<id>`, a list of the three as a record stores them) |

A node's figures on the page are those of its current build, as in the status document's;
`latest` shows each record as it is stored.
Each record that finalizes builds the page again: the 24 h figures, the points and the latest
blocks, with a sort of the week's records. The tables, a median per node and two per comparator
in each row over the week, wait for 1 % of new records: at 25 s blocks with 8 nodes (about
24,000 records) a build is an estimated 60–70 ms, once in about 240 blocks. A point names
no node and carries f32s, so with 4 nodes the first answer's points are about 110 KB of JSON (a
test checks under 120 KB) and each page holds about 0.15 MB in memory (0.25 MB with 8 nodes).
Every answer also carries the summary, the headline, the tables and the latest blocks: about 10
KB with 4 nodes, 20 KB with 8 (estimates).

The desktop's page (`ui/src/pages/performance.rs`), Compare, is a sidebar entry under the
Overview, offered while the network shown has two nodes or more, at Ctrl+2. It shows
the network the window shows, whose chip its header has, as the overview's, and the
sidebar's network switch picks it. While it is on screen in a shown window it asks at once and every
30 s, one ask at a time, and takes an answer only when `rev` or `summary.seq` moved or a point is
new, so the website's repeated answers re-render nothing. The cause line and the baseline picker are
built again only when their words or their nodes and pick change, not with each record, herd
event or clock tick. A table wider than its card, with many nodes, scrolls sideways inside it,
its cells on one line. Its sections, in order:

| Section | Shows |
|---|---|
| Efficiency | the status document's figures per node, asked at once and every 30 s while the page is shown: a switch between Costs (sync time, sync CPU-seconds per 1,000 blocks, sync bytes written and received per block, CPU and bytes written per block at the tip, data per block, restarts; the lowest bold among the rows that qualify) and Peers (TCP turn-aways per hour, TCP handshake, median ping, bytes per peer·minute at the tip, open files), each column sortable, with the node's state and herd word ([MULTI-NODE.md](MULTI-NODE.md#overview)). Each cell is the figure alone ("2 days", "250.0 kB"); its tooltip says what it counts and how: the wall and running time of a sync, a partial sync's start, the load beside it and "synced under different load", the mode beside data per block, ping p90 and stalled pings, the CPU and peers per peer·minute, the soft file limit |
| Over the same blocks | each node's cost over the block range all of them synced, from `compare_nodes`, asked only when its Calculate button is pressed |
| Block timings, without a page | one card, "Block arrival and getblock", that says why there are none: "Arrival measuring is off · Zeal settings" (the link opens Zeal settings at the switch), "Measuring is paused: chain split on {network}" (the herd reports a split), "Needs 2 synced nodes on {network} that answer RPC: n synced, m answering" (counted from the nodes' own state: synced is running with its last answer at the tip, answering is running with an answer under 30 s old), "Measuring starts once 2 synced nodes on {network} keep answering" (the page's `summary.measuring` is false with enough nodes), "No block measured yet on {network}. The charts appear after the first measurement." (a `null` answer), or "Reading block timings…" before the first answer |
| Head | with a page: "Updated hh:mm" (the newest record) and the probes' tick; the baseline: a picker that reads the settings again and writes only `perf.baseline` of the network with `set_settings`, and goes back to the baseline stored when the write fails (on the website an admin may not write it while `headless.toml` sets `[perf]`); a viewer sees "Baseline: {name}" as text. A cause above still shows as a line under it while a page is held. A failed ask shows "Could not read block timings · Retry" (the error in its tooltip) until an ask succeeds, not in the app's error banner, and the page held stays |
| Block arrival (24 h) | each comparator's `headline` arrival as "{baseline} vs {comparator}: …"; a column per node: blocks ("mines: arrival not compared" for a Testnet miner), mean lag, the shares at 0, 1, 2 and 3 or more ticks, and the median peer count. Beside it, once a point is charted, "Arrival lag": each block's lag as a dot and the rolling mean of its last 15 as a line, from 0 |
| getblock (24 h) | each comparator's `getblock` words and saving; a column per node over the `common_n` blocks every measured node has a time for: blocks, mean, median, the half-sample mode and the 95th and 99th percentiles (from 100 blocks). Beside it, once a point is charted, "getblock": each block's time as a dot and the rolling median of its last 15 as a line, on a log axis (ticks at 1, 2 and 5 of each decade; a value at or below 0 is not drawn). Each chart draws the page's points, the last 720 blocks by time, each node in its colour (its place in the list); the legend, the tooltip and the Table button name every line |
| Reliability (24 h) | a column per node: seen, untimed, missing, probes with their errors and timeouts and mean time, and `getblock` errors, timeouts and skips; under it the network's stale and split blocks and dropped sightings |
| By size and by transactions (7 days) | a row per bin with a figure: its blocks every measured node has a `getblock` time for (which may be 0), each node's median `getblock` over them (a node not measured now, over its own) and its mean lag over its own, then for each comparator "{baseline} vs {comparator}", with the baseline the subject as in the headline: the ratio's words, and how much sooner or later the baseline shows a block on average ("240 ms sooner", "no clear difference" when the 95 % interval spans 0; from `min_n` blocks, else "—") |
| Latest 10 blocks | newest first: the height, marked "stale" or "split" for a flagged block, the size in kB to 3 decimals, and per node its lag in s and `getblock` in ms ("missing" for a block not on its chain, an error, timeout or skip by name), "—" where neither was measured |
| How this is measured | closed by default: the measuring rules in 6 lines |

## Cost

Per probed node, about 60 probes a minute, which read a `watch` in the node, one `getblock` per
block, and `getblockchaininfo` once per block instead of 6 times a minute: with `getinfo`,
`getmempoolinfo`, `/ready`, `getpeerinfo` and two `/metrics` reads, about 68 requests a minute
at 75 s blocks. While its probes fail, the usual 12 and the backed-off probes
([The prober](#the-prober), "Failures"). A prober wakes about twice a second (its timer and
its answer). On disk, about 500 B per record with 4 nodes: about 0.6 MB a day per network at
75 s blocks. In the Alerts task's memory, about 230 B per record with 4 nodes: about 1.9 MB per
network for 7 days at 75 s blocks, 5.6 MB at 25 s.

## Testing

`perf/tracker.rs`'s tests cover each rule of [Records](#records), and a seeded simulation of
20,000 blocks with a busy node shows the timed rule's mean lag difference within 3 standard
errors of the truth, and the old rule (gaps of 2 ticks, the answer's time) biased by over 3.
`launcher_types::perf::stats`' tests check perf.zfnd.org's own test vectors and the golden fixture
([Statistics](#statistics)). `tests/alerts_perf.rs` checks that a syncing fake gets no probe and no
`getblock` while two synced ones are probed, and `tests/recorder.rs` the files.

`perf/summary.rs`'s tests check the comparisons with the baseline, a build change, the flagged
records, the window and the probe health, and the page: the newest 720 points not flagged, by
time, with their trends equal to the statistics' rolling ones; the points' values by `ids`, to
0.01 ms, and their JSON size; `since`; `rev`, which a new record leaves and the baseline, a
build, a pruned point or a new store change; the bins over the week without the empty ones, and
built again only after 1 % of new records or a new `rev`; the latest 10 with their flags; the
headline in the digest's words; and no new page while the figures did not change. In `tests/alerts_perf.rs`, three synced fakes on one
schedule, a block every 3 s, and a syncing one run on a 250 ms grid with no warm-up, each phase
until the status document shows what it checks (about 75 s in all, not a fixed 2 minutes): the
baseline reads about 1,500 ms sooner than the fake 1,500 ms late, "× faster" than the one whose
`getblock` is 20 ms slow, which then stalls and misses blocks, the syncing one is never probed,
`/status` has `perf` and `day` (from two ready 1-minute rows stored before the start, so the
ready window does not wait for the minutes' edges), and the network's page has the records'
points. The blocks stay
3 s apart because a record opens 15 s after its first sighting, with the members of that moment:
at a block a second the stalled fake would leave the set 6 blocks behind before the record of
the block it missed opens. A node whose probes keep failing is left out of the records from the
tick after its probes tell nothing, and one without `getbestblockheightandhash` is not a second
node: from the tick after its first answer the network is not measured, and its monitor drops
the other's prober. These tests wait for those events, not for a fixed time. With perf off in
the settings nothing is probed and a synced node gets M3's requests over 20 s. An ignored test runs the real 1 s grid for 3
minutes: 60 ± 2 probes a minute per node and one `getblock` per block (run with
`--include-ignored`).

`tests/perf.rs` covers the probe set's ticks, and a sighting that finds the queue full. It runs
probers on tokio's paused clock against a scripted node: three probers on one grid, a 2.5 s stall, one probe in flight, a 4 s `getblock` beside the ticks with a
third new block skipped, each way a probe becomes untimed, the back-off of failing probes, and
the wake at their 6th failure in a row.
It also runs a node's monitor against fake-zebrad, whose chain can be put on a shared schedule
with lags, jitter, skipped heights and block sizes, and slowed (`FAKE_ZEBRAD_RPC_DELAY_MS`,
`FAKE_ZEBRAD_GETBLOCK_DELAY_MS`; [DEVELOPMENT.md](DEVELOPMENT.md#run-the-app)), and checks that
probes that fail leave the usual polls, the fresh statistics and `rpc_error` alone. fake-zebrad
sends `getbestblockheightandhash`'s hash as zebrad does, as 32 numbers.

The answers' shapes are checked against real nodes twice. `rpc.rs`'s tests read the answers a
real zebrad 8.0.0 gave on Regtest (`tests/fixtures/zebrad-8.0.0-*.json`): the probe's 32
numbers name the block that `getblockhash` and `getblock` name in hex, and `getblock` gives perf
its size, transaction count and parent; the hex form is read too. `tests/real_zebrad.rs`, which
CI's "Real-zebrad contract tests (Linux)" job runs against the pinned zebrad, mines blocks on
Regtest and runs a prober against it: each block's sighting must carry `getblockhash`'s hash for
its height and `getblock`'s facts with its parent's hash, so a node whose answers perf cannot
read fails CI.
