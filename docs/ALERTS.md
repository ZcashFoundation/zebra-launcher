# Alerts

Zeal raises alerts about the nodes it runs and their chains: a chain split, a stall, a first
sync, an end of support, a node it gave up on. This page says when each is raised and what it
says. The rules are `crates/launcher-core/src/alerts/rules.rs`; the alert type is
`launcher_types::alerts::Alert`.

So far only the rules are built. The task that runs them every 30 s, keeps their state in
`alerts.json`, and sends alerts to the webhook, `events.jsonl` and the desktop's alert list
comes later in M5 (`work/DESIGN-M3-M6.md` §4.4).

## An alert

| Field | What it holds |
|---|---|
| `at` | When it was raised, in Unix seconds |
| `kind` | `chain_split`, `stalled`, `gave_up`, … (the tables below) |
| `network`, `node` | What it is about; `node` is absent for an alert about a network |
| `text` | One line, starting with the kind in capitals: `GAVE UP zebrad-mainnet: port_in_use after 0 automatic restarts` |
| `detail` | What the node or the system said, free text, at most 1,000 bytes; often absent |

`text` is built only from typed values: node ids, the network, heights, hashes, the phase,
exit classes, the kind of an RPC failure, counts and times. A hash a node gave appears only if
it is hex; anything else reads `?`. What a node or the system wrote, such as an exit's detail
or a panic message, goes to `detail`, which only the webhook and `events.jsonl` add to the
text. So `text` is safe to show and send anywhere.

## Rules

The rules run on one observation of every node (its phase, run, restarts, statistics with
`/ready` and its end of support, best header, lifetime counters, the kind of a failing RPC
call, its last exit, and whether the user asked it to stop) and of each network's chain
splits (`HerdView.splits`, [HERD.md](HERD.md#splits)). A network's **top** is the highest tip
of its nodes that should run (Starting, Running or Backoff) and answered within 45 s.

| Alert | Raised when | Cleared, or how often |
|---|---|---|
| CHAIN SPLIT | The herd reports a split (two groups of nodes on chains that differ more than 3 blocks below their tips) on 2 evaluations in a row. The text names both sides with their tips, the last common block, both hashes at the first block that differs, and whether the split is past the 1,000-block rollback window | SPLIT RESOLVED once the split is missing on 2 evaluations in a row. A split is known by its network and the ids on each side, so a node joining a side makes it a new split |
| CHAIN STALLED | A network's top has not risen for 30 min on Mainnet or 60 min on Testnet, and one of its nodes has synced | CHAIN RESUMED at the next rise |
| STALLED | A node that should run has had no rise in its height or its best header for 30 min, or 2 h while Starting (a database migration can take that long), and it is stale, more than 3 blocks below the top, or still Starting. The text gives the phase, the last height, the restarts and the RPC failure's kind | RECOVERED at its next rise. A new run's first answer starts the count again, and is no rise |
| SYNCED | The node's first `/ready` 200; without a health port, its second poll in a row at the tip (`at_tip`). The text gives the wall time since its first start, then, from its lifetime counters, the time it ran, its CPU-seconds and the bytes it wrote, its tip, and "partial from S" when it started above height 0 | Once per node |
| SYNC TIMEOUT | A node that started at height 0 is not synced 96 h, in wall time, after its first start | Once per node |
| END OF SUPPORT | The release's estimated end of support is 14 days away or less | Once per node and end-of-support height |
| RETIRED | The node halted at its end of support, or the network's top passed that height | Once per run |
| GAVE UP | Zeal stopped restarting the node, for any reason but an end-of-support halt, and the user did not ask it to stop. The detail is the exit's | Once per failure: the next failed start raises it again |

Alert kinds for disk space, verification, Zeal's own errors, peer sets, follow mode and the
daily digest exist in the type and get their rules later in M5.

## Time

Timers add up the **monotonic** time between evaluations, at most 2 minutes per evaluation.
A laptop's suspend therefore never makes a node look stalled, and the timers start at 0 when
Zeal starts. Only SYNC TIMEOUT and END OF SUPPORT read the wall clock: a sync's wall time
counts the time Zeal or the computer was off, as consmon counts it.

## Sync record

Zeal keeps one record per node from the first time it sees the node start: when that was,
the height at its first answer (above 0, the sync is partial), its lifetime counters then and
at its sync, and whether SYNC TIMEOUT was raised. Deleting a node's data or removing the node
forgets the record and every other state about the node, so its next start is a first start.

## State across restarts

What the rules remember besides their timers is saved: the alerts raised and not cleared, the
evaluations in a row a split has been seen or missed, the values the once-only alerts were
raised for, and the sync records. A restart therefore sends nothing again: a split still open
is not raised twice, and a stall still going is not cleared until the node rises.
