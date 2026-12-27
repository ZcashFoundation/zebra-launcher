# Alerts

Zeal raises alerts about the nodes it runs and their chains: a chain split, a stall, a first
sync, an end of support, a node it gave up on; about their disks and peers; and about itself.
This page says when each is raised and what it says. The rules are
`crates/launcher-core/src/alerts/rules.rs`; the alert type is `launcher_types::alerts::Alert`.

The Alerts task ([below](#the-alerts-task)) runs the rules every 30 s, keeps their state and
every alert on disk, and publishes the status document (`crates/launcher-core/src/alerts/status.rs`).
The Notifier sends them to a webhook, with a heartbeat and a daily digest ([below](#webhook)),
and the [status server](#status-server) serves the document over HTTP. On the desktop the
Overview's problems strip shows the open alerts and Zeal settings holds the webhook's settings ([below](#on-the-desktop)).

## An alert

| Field | What it holds |
|---|---|
| `at` | When it was raised, in Unix seconds |
| `kind` | `chain_split`, `stalled`, `gave_up`, … (the tables below) |
| `network`, `node` | What it is about; `node` is absent (not `null`) for an alert about a network, and both are for one about a volume, a release or Zeal |
| `text` | One line, starting with the kind in capitals: `GAVE UP zebrad-mainnet: port_in_use, 0 automatic restarts since Zeal started` |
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
| CHAIN SPLIT | The herd reports a split (two groups of nodes on chains that differ more than 3 blocks below their tips) on 2 evaluations in a row. The text names both sides with their tips, the last common block, both hashes at the first block that differs, and whether the split is past the 1,000-block rollback window | SPLIT RESOLVED once the split is missing on 2 evaluations in a row while every node it was first seen with that Zeal still has is Running and answered within 45 s: the herd cannot check a split while one of its nodes restarts, has failed or is stopped, so such an evaluation counts for nothing. A split is known by its fork (the network, the first height where the sides differ and their two hashes there), so a node joining or leaving a side, or removed from Zeal, is the same split |
| CHAIN STALLED | A network's top has not risen above its highest for 30 min on Mainnet or 60 min on Testnet, and a node with that top is at the tip now (`/ready` 200, or `at_tip` above height 0), so a syncing node that stalls alone is no stalled chain. While the top is below its highest, because the node that had it restarted, failed or went stale, the time counts for nothing: a lower node's climb, or the node's return to the block it had, is no rise. Once a node's data is deleted, its network changes or it is removed, the next top is the new highest | CHAIN RESUMED at the next rise above the highest |
| STALLED | A node that should run has had no rise above its highest height or best header for 30 min, or 2 h while Starting (a database migration can take that long), every step of which it was stale, more than 3 blocks below the top, not at the tip by its own statistics (`at_tip` above height 0: a lone node that stops mid-sync, or one with no peer that never gets its first block), or still Starting: a step fresh at the tip, as in a Testnet lull, ends the count. A restart does not: a node that crashes at the same block every few minutes stalls, and a new run's first answer is its new baseline. The text gives the phase, the last height, the restarts and the RPC failure's kind | RECOVERED at its next rise; a new run's first answer is no rise |
| SYNCED | The node's first `/ready` 200; without a health port, its second poll in a row at the tip (`at_tip`). The text gives the wall time since its first start, then, from its lifetime counters, the time it ran, its CPU-seconds and the bytes it wrote, its tip, and "partial from S" when it started above height 0 | Once per node, and never for a node whose first answer was already at the tip (`/ready` 200, or `at_tip` above height 0): it synced before Zeal saw it |
| SYNC TIMEOUT | A node that started at height 0 is not synced 96 h, in wall time, after its first start | Once per node |
| END OF SUPPORT | The release's estimated end of support is 14 days away or less | Once per node and end-of-support height |
| RETIRED | The node halted at its end of support, or the network's top passed that height | Once per node and end-of-support height, or per halt, by its time, when the height is not known. A halted node has no statistics, so its halt is known by the height its statistics last gave, the end of support its top passed before its hourly check halted it. Not per run: run ids start again at 1 with Zeal, and the saved state outlives them |
| GAVE UP | Zeal stopped restarting the node, for any reason but an end-of-support halt, and the user did not ask it to stop. The detail is the exit's. In headless, where Zeal revives a node that gave up ([MULTI-NODE.md](MULTI-NODE.md#revive-after-a-give-up)), the text ends with the revive's time in UTC: `GAVE UP zebrad-b: crash, 4 automatic restarts since Zeal started; revive at 14:05 UTC`. The restarts are all the node's since Zeal started, revives included, not only this failure's | Once per failure: the next failed start raises it again, a revive's included |

### Disk, releases and Zeal

These rules read the volumes that hold the nodes' data folders, read every minute (a reading
over 5 minutes old counts for nothing), the releases Zeal lists, and Zeal's own health. They
are about no one network.

| Alert | Raised when | Cleared, or how often |
|---|---|---|
| DISK LOW | A volume's free space has been under the larger of 50 GiB and 5 % of its size for 5 min, or is under 10 GiB: "critical", at once. The text names the nodes on it, its free bytes and its size | DISK OK once it has been over 1.25 times that threshold for 5 min. A volume that has held no node's folder for 5 min is forgotten: its DISK LOW closes with no alert, and a later one on it is raised again |
| VERIFY FAILED | A release failed verification, so Zeal will not run it. The text gives its kind and tag (`?` for a tag that is not one), the detail the reason | Once per release |
| ZEAL ERROR | One of Zeal's tasks restarted after a panic (`restart`: a herd's checks, PeerWatch, the network crawl, the Alerts task or the Notifier), the Recorder's history or perf-record writes have failed for 5 min, or the Recorder has published no row for 6 min (1 min to count as failing, then the 5: its thread hangs, as on a folder on a mount that hangs), or it or the resource hub that feeds it ended after a panic, which a restart of Zeal mends (`recorder`), or the webhook's deliveries for 1 h (`webhook`) | At most once an hour per kind: a failure that goes on raises it again each hour, and the restarts in between raise nothing |

### Peer sets

These rules read each node's PeerWatch sample ([PEERS.md](PEERS.md#alerts)): its inbound and
outbound peers, and how many of the outbound ones are in their largest group (an IPv4 /16 or an
IPv6 /32, an IPv4-mapped address counted as IPv4). A sample counts while it is of the node's
current run, not stale (3 failed polls in a row) and at most 5 minutes old. One that does not
count is never read as 0 peers: the counts stand still until the next one that does. A Zakura
with P2P v2 connections, which its `getpeerinfo` leaves out (the Peers page says so), is left
out of these rules, as a node and as a sibling: its open NO OUTBOUND, CONCENTRATED and
UNREACHABLE close at once with PEERS OK, SPREAD and REACHABLE ("has P2P v2 connections, which
Zeal does not count"), whether it is reachable is no longer known (the status document and
digest stop naming it), and its counts start again when it has none.

| Alert | Raised when | Cleared |
|---|---|---|
| NO OUTBOUND | A Running node (not Starting) has had no outbound peer for 10 min: it cannot sync | PEERS OK after 5 min with one or more |
| CONCENTRATED | Mainnet only: a node with 8 outbound peers or more has had half of them or more in one group for 30 min | SPREAD after 30 min with fewer |
| UNREACHABLE | A node has had no inbound peer in 6 h of Running, so has every other Running node on its network, and none of its Running nodes has had one for 6 h. That last count stands still while none of them can be read, so a sibling that held the inbound slots and stops, restarts or fails still counts from its last inbound peer | REACHABLE at the first inbound peer of any of them |

Zebra and Zakura peers keep one connection per IP, inbound or outbound, so nodes on one
machine share its peers: each may have few, and one can have no inbound peer because a sibling
holds the slots. Only all of them together say that the machine is unreachable: NAT, a
firewall, or a listen address on 127.0.0.1. Half the outbound peers in one /16 is abnormal on
Mainnet, where a 2023 crawl found the largest /16 holding 6 of 122 nodes; no Testnet crawl
exists to set a threshold from.

Each node is also **reachable** or not, for the status document and the Peers page: reachable
from its first inbound peer, not reachable once it has had none in 6 h of Running, and not
known before either. A node whose sibling has inbound peers can be not reachable with no
UNREACHABLE.

VERSIONS is follow mode's ([HEADLESS.md](HEADLESS.md#follow-mode)), raised as it makes each
change, outside the rules: a node made for a release new in the window, one removed with its
data, a release unavailable after 2 days of failed downloads or verifications, and a new node
not started for low disk or for a folder in `<data>/nodes` it did not make (once, until it
starts). The daily
digest is the Notifier's ([Digest](#digest)). TEST is `zeal-headless notify-test`'s
([HEADLESS.md](HEADLESS.md#commands)), sent once to the webhook and recorded nowhere.

## Time

Timers add up the **monotonic** time between evaluations, at most 2 minutes per evaluation.
A laptop's suspend therefore never makes a node look stalled, and the timers start at 0 when
Zeal starts. Only SYNC TIMEOUT, END OF SUPPORT and the hour between two ZEAL ERRORs of one kind
read the wall clock: a sync's wall time counts the time Zeal or the computer was off, as
consmon counts it. A time they stored while the clock was ahead (a computer that booted with
its clock wrong) is taken as now once the clock reads earlier, so neither waits for the
clock to catch up.

## Sync record

Zeal keeps one record per node from the first time it sees the node start: when that was,
the height at its first answer (above 0, the sync is partial), its lifetime counters at its first
recorded row with a height and at its sync, the load on the computer then and at its sync (the computer's busy CPU-seconds and
recorded seconds, and every other series' lifetime CPU-seconds by name, from the Recorder's
newest rows), and whether SYNC TIMEOUT was raised. A node whose first answer is already at the
tip, as one that ran before Zeal's alerts did or that was added over a synced data folder,
synced before Zeal saw it: its record says so and times no sync. Deleting a node's data forgets
the record, so its next start is a first start, and so does moving the node to another network,
whose chain's sync is timed from its own first start (or is one before Zeal saw it, over a
synced state of that network); what the node raised stays, so a failure or an
end of support it is still in raises nothing again. Removing the node forgets every state about it but the splits it is in,
and so does a `zeal-headless` start whose config no longer names it.

## State across restarts

What the rules remember besides their timers is saved: the alerts raised and not cleared, the
evaluations in a row a split has been seen or missed, the values the once-only alerts were
raised for, the releases VERIFY FAILED named, when each kind of ZEAL ERROR was last raised,
whether each node is reachable, when each open split was raised, each node's end-of-support height, and the sync records. A volume
is known by its label, a node by its id: no peer address is saved. A restart therefore sends nothing again: a split still open
is not raised twice, and a stall still going is not cleared until the node rises.

## The Alerts task

One task (`crates/launcher-core/src/alerts/actor.rs`), started by `launcher_core::zeal::start`,
runs the rules and builds the status document. It asks no node anything: it reads what Zeal's
other actors publish, the registry's nodes with their status, statistics, best header, RPC
failure, metrics and log counts, the herds' views, the Recorder's newest rows, the volumes,
PeerWatch's samples, the releases, the webhook's health and the crawl's cost.

- **Every 10 s** it builds the status document and publishes it (`watch<Arc<StatusDoc>>`,
  which the app's state holds).
- **Every third tick**, before that, it runs the rules. When what they remember changed it
  replaces `alerts.json`, so at most once in 30 s besides the forgets below; then it appends their alerts to
  `events.jsonl` and sends them on a channel of 256 to the [Notifier](#webhook); an alert
  the Notifier does not take (its channel full or the Notifier gone) is not sent, with a
  warning. In that order: a crash in between loses an alert rather than sending it twice.
- **Forgetting.** Deleting a node's data, moving it to another network, or removing the node,
  has the registry tell the task,
  which forgets the node's sync record, or every state about the removed node
  ([Sync record](#sync-record)), and replaces `alerts.json` at once: a quit or a panic before
  the next step does not bring it back, for a node that may get the same id.
- **Raised elsewhere.** Follow mode sends its VERSIONS on the same channel; the task keeps,
  saves, appends and sends each at once, as a step's alerts.
- **Perf.** Every tick it also steps each network's perf probe set, publishes its plan, and
  turns the probers' sightings into one record per block, which go to the Recorder and to the
  last 7 days it keeps; when a record finalizes, it sums them into the network's figures
  ([PERF.md](PERF.md#figures)).
- **After a panic** a task beside it starts it again 10 s later from `alerts.json`, with the
  same outputs, and adds the restart to Zeal's shared count of its tasks' restarts, which the
  herds, PeerWatch and the Notifier add their restarts to as well, so the next
  evaluation raises ZEAL ERROR. The timers start again at 0, as after a Zeal restart.

### Files

Both are in `<data>/zeal/`. They hold the alerts' texts and details and the rules' keys, which
name nodes by id and volumes by label: no peer list or address book enters them.

| File | What it holds |
|---|---|
| `alerts.json` | `{"version":1,"rules":…,"recent":[…]}`: what the rules remember ([above](#state-across-restarts)) and the newest 50 alerts, which the status document shows after a restart. Written whole to a temporary file, then renamed over the old one. Read at the start up to 4 MiB: a file that cannot be read, is larger, is not JSON or has another version starts the alerts empty, with a warning, and is replaced at the next change |
| `events.jsonl` | Every alert, a JSON line each with its `detail`. Before an alert would take it past 5 MB it becomes `events.jsonl.1`, replacing the one there: one old file is kept. A move that fails, as on Windows while a reader holds the file, is logged and the alert appended; a later alert tries again |
| `outbox.json` | The Notifier's: `{"items":[{"queued_at":…,"alert":…}],"dropped":…,"last_ok_at":…}`, the alerts the webhook has not taken, oldest first, with their `detail`, and the counts the status document shows. Replaced whole at each change, through a temporary file: once for all the alerts that come together, up to 200 ([Outbox](#webhook)), and once per alert the webhook takes or refuses. Read at the start up to 4 MiB, keeping the newest 200; a file that cannot be read, is larger or is not JSON starts the outbox empty, with a warning. It never holds a URL |

## Webhook

The Notifier (`crates/launcher-core/src/alerts/notifier.rs`), started beside the Alerts task,
sends the alerts to a webhook. Its settings are `launcher.json`'s `alerts` section
(`launcher_types::alerts::AlertSettings`); a file without it takes the defaults.

| Setting | Default | What it does |
|---|---|---|
| `webhook_url` | none | Where alerts are POSTed. Without one, nothing is queued |
| `webhook_format` | `text` | `text` sends `{"text":"[<name>] <text>"}`, which Slack and Google Chat take (Google Chat refuses other keys); `json` sends `{"zeal":"<name>","alert":<alert>}`. `<name>` is Zeal's name, `zeal` when it has none. The `detail` follows the text on a new line, or is the alert's own field |
| `heartbeat_url` | none | GET every 5 minutes, for a dead man's switch |
| `digest` | on | The [digest](#digest) |
| `unreachable` | off on the desktop, on in `zeal-headless` | UNREACHABLE and REACHABLE are sent too. Off, they are still in `events.jsonl` and the status document, but not POSTed: a desktop behind NAT is unreachable by design |

Both URLs must be `http://` or `https://` URLs with a host, at most 2 KiB, with no whitespace: a setting that
breaks this is refused without naming the URL, and a hand-edited `launcher.json` that holds one
loads without it, with a warning that does not name it either. As the URLs often carry a token,
`launcher.json` is owner-only (mode 0600) on Linux and macOS, with its copies: a save makes one
that gives other users access 0600 and logs that once, with its path, not the URL
([SECURITY.md](SECURITY.md#threat-model-summary)).

- **Outbox.** At most 200 alerts wait in `outbox.json`, which outlives a restart; a new one past
  that drops the oldest, and the drop is counted. The Notifier takes the alerts waiting on its
  channel together, up to 200 at a time (an evaluation's come at once), and saves them in one
  write, so a burst costs one replacement of the file and one flush to the disk, not one per
  alert. Until that write ends the alerts taken are only in memory: a crash, a power loss or a
  panic of the Notifier before it ends loses them, up to 200. The alerts still on the channel
  survive a panic, as the restarted Notifier takes them, but not a crash or a power loss.
- **Delivery.** POSTs go out one at a time, oldest first, each with a 10 s limit and no
  redirect followed. A 2xx takes the alert out. A 4xx other than 408 and 429 is permanent: the
  alert is dropped, counted and logged with the status only. Anything else, and a failure to
  connect, sends it again after a wait that starts at 30 s and doubles to 10 min, or after the
  answer's `Retry-After` in seconds when that is longer, capped at 10 min. The wait counts
  the time the computer sleeps, so a POST due during a sleep goes within a minute of the wake.
  A new `webhook_url` is tried at once; any other change of the settings keeps the wait. The
  answer's body is never read.
- **Health.** The status document's `zeal.webhook` has the outbox's `pending` alerts, the
  `oldest_pending_at`, `last_ok_at`, `dropped` and the URL's `url_hash`. A webhook whose POSTs
  have failed for an hour, with none taken in between, raises ZEAL ERROR `webhook`. Any answer
  proves the webhook reachable, so a 4xx that drops an alert ends a failure; but a webhook that
  refuses 3 alerts in a row, or answers 401, 403, 404 or 410 (revoked or deleted), fails until
  it takes one again or its URL changes.
- **Heartbeat.** Every 5 minutes Zeal logs a `zeal::heartbeat` line with the outbox's counts,
  and GETs `heartbeat_url` only while the Alerts task ticked in the last 90 s, no alert has
  waited over 30 min for the webhook and the webhook does not refuse every alert, as above: a
  monitor on the other end then hears of a Zeal that hangs or cannot deliver as well as of one
  that stopped. An alert queued while the clock was ahead has waited since the clock read
  earlier. The refusals are counted in memory, so a restart of Zeal forgets them. The alerts kept after the
  `webhook_url` is removed wait for nothing, so they do not stop the GETs.
- **After a panic**, or when no HTTP client can be built, a task beside the Notifier starts it
  again 30 s later from `outbox.json`, with the alerts that came in between, and adds the
  restart to Zeal's count, so the next evaluation raises ZEAL ERROR `restart`.

### Digest

Ten minutes after the start, then every 24 h, the time the computer sleeps included (one due
during a sleep goes within a minute of the wake), the Notifier queues a DIGEST built from the
status document and the Recorder's rows a day apart. Its text is `DIGEST: 3 nodes, 0 active
splits`; its detail has a line per network (its top, the herd's state, a chain stall), per
active split (its sides, the first height where they differ, for how long), per node and for
Zeal:

```text
zebrad-a: running · tip 3,651,198 · 12 in / 25 out · book 4,839 · no inbound for 6 h · synced in 4h31m · CPU 0.41 cores over 24 h · RSS 3.1 GB, peak 3.4 GB · data 268.0 GB · 12.0 GB written in 24 h · 2 restarts in 24 h
Zeal: 58 requests/min · CPU 0.004 cores · RSS 41 MB · webhook 1 pending, 2 dropped, last sent 5m ago
```

A network measured for perf has a line comparing each node with its baseline
([PERF.md](PERF.md#figures)):

```text
Mainnet perf: zebrad-a vs zakura-b: 240 ms sooner on average (95 % interval 211–270 ms, 1,104 blocks), getblock 1.31× faster
```

A node's line, and Zeal's, leaves out what is not known. The CPU average and the bytes written come from
its newest row less the one a day before, when both rows measured them (a node's under
Rosetta measures no CPU, and the OS can refuse its I/O counters); the restarts are its
automatic restarts since the digest before. The digest goes only to the webhook.

## On the desktop

- **Problems strip.** The Overview's strip ([MULTI-NODE.md](MULTI-NODE.md#overview)) lists the
  alerts still open about the network it shows and about no network (Zeal, a volume): a raise
  whose clear (RECOVERED, CHAIN RESUMED, SPLIT RESOLVED, DISK OK, PEERS OK, SPREAD, REACHABLE)
  has not followed for the same node, network and volume. Each shows its time, its kind, its
  node by display name and the rest of its text, where every other node id (a DISK LOW's
  nodes, a CHAIN SPLIT's sides) is a display name too, as in the herd's split lines; a node
  removed since keeps its id. The alert's `text` keeps the ids, so the webhook and
  `events.jsonl` stay stable when a node is renamed. Every alert, newest first, is behind
  History.
  It asks for the document at once and every 30 s
  while it is on screen in a visible window, with the `get_status_doc {alerts}` command, which
  answers from the Alerts task's newest document and asks no node.
- **Zeal settings → Alerts.** The webhook URL and format, the heartbeat URL, the digest, whether
  UNREACHABLE is sent (off on the desktop by default), and the status server, off by default,
  with its address (`127.0.0.1:9900` offered), read as Zeal starts. A URL that is not `http://`
  or `https://`, longer than 2 KiB or with whitespace, or an address that does not parse, is
  marked and Save stays off; `set_settings` refuses the same URLs. The fields are saved
  together from the form's sticky bar. The desktop's Zeal settings shows
  the URLs; diagnostics carry only their hashes.
- **Peers.** The Churn card's caption reads each node's `reachable` and `in` and its network's
  `unreachable` ([PEERS.md](PEERS.md#alerts)).

## Status document

One JSON document (`launcher_types::status::StatusDoc`) says how Zeal and its nodes are doing:
the [status server](#status-server) serves it, the desktop's Overview and Peers pages ask for it
(`get_status_doc`, the Peers page without the alerts), and the daily digest reads it.
It is built from the same view as the rules, with no I/O, so the website can serve it too.
Times are Unix seconds; a value not known is `null`.

| Field | What it holds |
|---|---|
| `zeal` | `version`, `mode` (`desktop` or `headless`), `name`, `started_at`; its own row's `cpu_cores` and `written_bps` over the last minute and `rss`; `requests_per_min`, its requests to all its nodes whose rate is known (`null` until one is: in its first 10 minutes, or while no node ran 10 minutes ago and runs now); `webhook`: `pending`, `oldest_pending_at`, `last_ok_at`, `dropped` and `url_hash` (`null` without a webhook); `p2p`, what Network crawling has cost ([MAP.md](MAP.md#network-crawling)): `since`, `cpu_ms`, today's `bytes_in` and `bytes_out`, `dials`, `open`, `asked` and `paused`, counts only, `null` while crawling is off |
| `updated_at` | When it was built |
| `volumes` | Each volume with a node's data folder: `mount`, `free` and `total` bytes |
| `networks` | Each network with a node: its `top` block (the herd's, or without a herd the highest fresh tip), `herd` (the herd's state: `agreed`, `split`, `off`, …), `chain_stalled` (CHAIN STALLED is open), `splits` (the herd's, each with its sides `a` and `b`, `last_common`, `first_divergent` with its `height` and both hashes, `past_rollback`, and `since`, when CHAIN SPLIT was raised for it, `null` before), `unreachable` (UNREACHABLE is open for its nodes), and `perf`, its perf figures over the 24 h up to its newest record (`null` before its first; [PERF.md](PERF.md#figures)) |
| `nodes` | Each node, below |
| `alerts` | The newest 50 alerts, oldest first, without their `detail` |

A node has its `id`, `name`, `kind`, `program` (as the node's settings write it, with
`verified`: `sigstore` or `minisign` for a release, its `commit` and the binary's `sha256`),
the `version` its RPC reports, its `network`, and:

| Field | What it holds |
|---|---|
| `state` | Its phase, with a failure's class: `running`, `starting`, `backoff`, `stopped`, `failed:port_in_use` |
| `pruned`, `restarts`, `uptime_secs` | Its storage, its automatic restarts since Zeal started, and how long its process has lived |
| `height`, `headers`, `behind`, `peers`, `ready` | Its tip, best header, blocks below its own estimate of the tip, connections and `/ready` |
| `rpc_error` | The kind of Zeal's failing calls to its RPC (`refused`, `{"status":401}`, …) |
| `stalled` | STALLED is open |
| `logs` | Its current run's `warn` and `error` lines |
| `now` | `cpu_cores`, `read_bps`, `write_bps`, `net_in_bps` and `net_out_bps` over the last minute, `rss`, and `blocks_per_min` over the last 10, `null` in its first 10 minutes on a network it changed to; a rate is `null` when either row did not measure it: one taken while the node was not running, one with no CPU figure (under Rosetta) for `cpu_cores`, one whose I/O counters the OS refused for `read_bps` and `write_bps`; `rss` is `null` when its newest row did not measure memory: taken while the node was not running, or with no sample of its run (`mu`); and `fds`, its open files (handles on Windows) in its newest row, with `fd_limit`, its main process's soft limit of open files, read with them every 30 s on Linux ([RESOURCES.md](RESOURCES.md#processes-threads-and-open-files)), `null` elsewhere, between runs and for `unlimited` |
| `lifetime`, `data_bytes` | Its lifetime counters (`cpu_secs`, `read`, `written`, `net_in`, `net_out`, `up_secs`), its current run's `peak_rss`, and its state folder's size |
| `sync` | Its sync record: `first_started_at`, `start_height`, `synced_at`, and the sync's `wall_secs`, `run_secs`, `cpu_secs` and bytes `written` (`null` when a row at either end has no CPU figure, or no I/O counters), and the load beside it: `sibling_cores`, the cores Zeal and the other nodes used from its first start to SYNCED, and `elsewhere_cores`, the cores the rest of the computer used then, the computer's busy CPU-seconds less every series'. Both divide by the seconds the computer's row recorded over the sync, never by the node's running time, which a stop shortens. A series that was not there at the first start counts from 0, as does one whose CPU-seconds fell (a node whose data was deleted, or that was removed and added again under its id, during the sync: what it used before counts as elsewhere), and a node removed before SYNCED counts as elsewhere. Both are `null` without the load at both ends (while it syncs, and in a record from before Zeal kept it), when the node's own `cpu_secs` is (its own CPU-seconds, not measured, would count as elsewhere), over no recorded second, and when negative. Another node whose rows have no CPU figure (under Rosetta) used no CPU-seconds by its counter: what it used counts as elsewhere. `null` for a node that synced before Zeal saw it |
| `efficiency` | `sync`: CPU-seconds per 1,000 blocks and bytes written and received per block from its first start to its sync, or to now while it syncs, once that spans 1,000 blocks; `tip_24h`: CPU-seconds per 1,000 blocks and bytes written per block over `day`, once it spans 100 blocks; each `null` while its CPU-seconds or bytes written are not known; `data_per_block` |
| `day` | Its ready time in the last 24 h ([RESOURCES.md](RESOURCES.md#the-recorder-thread), "Ready window", summed over pairs of minute rows it was ready at, so a restart and its catch-up stay out): `cpu_pct` (% of a core), `hours`, `rss_peak` (the most memory of those minutes), and the sums `cpu_secs`, `secs`, `written`, `blocks`, `peer_secs` and `net_bytes`, of which `cpu_secs` (and `cpu_pct`) and `written` are `null` when a minute row had no CPU figure or no I/O counters; `null` without ready time |
| `eos` | Its release's end of support: `block_height`, `estimated_time` |
| `zeal_requests_per_min` | Zeal's requests to it, over the last 10 minutes; `null` when either row was taken while the node was not running, as for the rates of `now` |
| `peer_set` | From a PeerWatch sample the peer-set rules may read: `in`, `out`, `out_top_group`, `joined_24h` and `left_24h` (peers that joined and left in the last day; `null` while a row from a day before is missing or is from before the node's network last changed, or after its counter fell), `reachable` (`null` until known), `turned_away_24h` (its failed TCP handshakes in the last day, `[obsolete version, timeout, other]`) and `handshake_ms_24h` (its successful TCP handshakes' mean ms in the last day, `null` also when none succeeded), each `null` as the joins are, from its metrics ([PEERS.md](PEERS.md#handshakes)), and the sample's `rtt_ms` (its peers' ping p50 and p90, `null` when no peer has one) and `ping_stalled` |
| `book` | Its address book by state, from its metrics' gauges: `live`, `stale`, `pending`, `new`, `failed` |

The document holds counts only. No peer address, user agent or address book enters it, nor the
alerts' `detail`, an exit's detail, a node's warning or its addresses; the webhook's URL is there
only as `url_hash`, the first 8 hex digits of its sha256.

## Status server

The status server (`crates/launcher-core/src/http.rs`) serves the status document over HTTP/1.1,
on hyper. `zeal-headless` serves it at `127.0.0.1:9900` unless its config gives another
`status_addr`. The desktop serves it only when `launcher.json`'s `status_addr` gives an address,
read as Zeal starts; one it cannot bind is logged as a warning, and Zeal runs without it.

| Request | Answer |
|---|---|
| `GET /`, `GET /status` | 200, the newest document as `application/json`. Each document is turned into JSON once, when the Alerts task publishes it, and requests are answered those bytes |
| `GET /healthz` | 200 `ok` while the last document came under 90 s ago on the monotonic clock, which a step of the wall clock does not move, else 503 `stale`: the Alerts task stopped ticking |
| Another path | 404 |
| Another method | 405, with `Allow: GET` |
| On a loopback address, a `Host` other than `localhost` or a loopback IP | 421, before any of the above |

- **Connections.** At most 16 at once: a 17th is closed as soon as it is accepted. HTTP/1.1
  only, no h2c.
- **Heads.** A request head of at most 8 KiB and 32 header lines (431 past them) that arrives
  within 5 s; a kept-alive connection that sends no new request closes after 5 s too.
- **Slow readers.** A connection whose client takes nothing of its answer for 30 s is dropped,
  which frees its slot. A connection has no other age limit: one that keeps asking stays.
- **No authentication.** Whoever reaches the address reads the document. It is loopback unless
  set otherwise, and an address beyond this computer is served with a warning in Zeal's log.
  No client address is logged ([SECURITY.md](SECURITY.md#threat-model-summary)).
- **Host.** On a loopback address, a request must name this computer in its `Host`
  (`localhost` or a loopback IP, with any port), else it gets 421: a web page whose name its
  DNS turns to 127.0.0.1 (DNS rebinding) sends its own name, so it cannot read the document
  from the browser. A proxy in front of a loopback address must pass such a `Host`. An address
  beyond this computer answers any `Host`.

The listener's bounds are in `http::serve`, which takes the number of connections and any
router: `zeal-headless`'s website serves its own routes through it
([HEADLESS.md](HEADLESS.md#the-website)).
