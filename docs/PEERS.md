# Peers

The Peers tab compares the peers of the Running nodes on one network, the first 8 in node
order. This guide says where each figure comes from, what it cannot say, and what Zeal keeps;
[ARCHITECTURE.md](ARCHITECTURE.md) describes the code.

## The four views

Above the cards are a chip per node, the Connected / Address book toggle, the book's state row
(All, live, stale, connecting, never connected, failed, and unknown while an entry has a state
Zeal does not know) and the Dashboard's ranges. While the tab is shown it asks Zeal, not the
nodes, for a report and for the history once a minute.

Each card has a one-line caption; the longer notes on what its figures mean are the caption's
tooltip.

- **Makeup.** Each node's address book by state, from its metrics gauges, in either set: now,
  as a bar up to the book's cap of 5,000 entries, with a patterned segment per state; over
  time, as stacked columns per node on one y scale. While no compared node has the gauges the
  card is one line: "Makeup · Needs the node's metrics endpoint".
- **Churn.** One chart per node, inbound and outbound on one axis: the peers that joined
  (in, then out) stand above zero, those that left below it, each direction with its own
  pattern. The heading adds the node's connected peers in and out. Under the chart, a node
  that has had no inbound peer in 6 h of Running gets the line "No inbound peers in 6 h"
  ([Alerts](#alerts)), whose tooltip says why: with UNREACHABLE open, "…on this node or your
  other nodes on this network: other nodes cannot connect to this machine (NAT, a firewall, or
  a listen address on 127.0.0.1)…"; when another node of its network has had one, "Your other
  node on this IP may hold the inbound slots …, or port N is not forwarded", N being its P2P
  port. Nothing before 6 h, once it has had an inbound peer, or while no node of its network
  has had one and UNREACHABLE waits for the others' 6 h.
- **Overlap** (two nodes or more). An UpSet table: a column per node with its set's size and
  source, and a row per membership pattern (● in the set, ○ not) with its count of IPs. The 15
  largest patterns get a row and "other patterns (n)" holds the rest, so the rows add up to the
  union of the sets.
- **Diversity.** Per node: entries, IPv4 and IPv6 shares, the share on the network's own port
  (8233, or 18233 on Testnet) of entries that are not inbound, the inbound share, and its groups
  (an IPv4 /16 or an IPv6 /32), with bars for the 10 largest; then 100 % bars of its IPs with a
  user agent, by implementation (Zebra, Zakura, zcashd, other) and by agent (the 5 most common,
  ordered by implementation, then by version, newest first).
  Each piece of a bar has its own pattern, and an implementation the same one on every node's
  bar; the agents' "other" is the bare track.

Overlap and Diversity follow the toggle and, for a book, the state row. The history cards
outline a column after a gap or a fallen counter rather than draw it as zero, and say "No
entries" or that no peer came or went only when every column was recorded.

## Where the data comes from

| | zebrad with `getnodeaddresses` | zebrad without it (every release so far) | Zakura |
|---|---|---|---|
| Connected set: `getpeerinfo`, once a minute | yes | yes | its listed connections |
| Makeup: the `candidate_set_*` gauges on `/metrics` | yes | yes | its legacy book |
| Handshakes: `zcash_net_peer_handshake_*` on `/metrics` | its TCP handshakes | its TCP handshakes | its TCP handshakes |
| Address book: `getnodeaddresses`, while a book view asks | the full book by state, or the gossiped set | none | none |

**The background poll.** PeerWatch asks every Running node for its connected peers with
`getpeerinfo` once a minute (`PEERS_EVERY`), whether the Peers tab is shown or not, each node at
its own second of the minute. With it the budget is ≤17 requests a minute while a node syncs and
≤12 once synced, for every node, the one on screen included
([RESOURCES.md](RESOURCES.md#what-the-monitoring-costs-zeal)): the Dashboard's Peers chart splits its
count by direction from PeerWatch's latest list, which can be a minute old. Makeup's gauges
come with the metrics page Zeal reads every 30 s, at no extra request.

From one list to the next PeerWatch counts the peers that joined and left, inbound and outbound
apart. A run's first list counts no joins: those peers came before Zeal looked. A failed poll
marks the node's chip in the Connected view with the failure's kind and keeps the last list; a
good poll clears the mark. After three failed polls in a row the list is dropped, the page says
the node's peers cannot be read, and the next good list again counts no joins. A node that stops
or is removed counts no departures.

## Address books

Zeal reads address books only while a book view shows them, on the desktop or on
`zeal-headless`'s website ([WEB.md](WEB.md#privacy-who-sees-what)), with `getnodeaddresses`,
which Zebra PR #12847 adds (no release has it yet). `zeal-headless` without a signed-in book
view never reads one.

- **When.** Each book report starts a fetch for every compared node whose last one is 5 minutes
  old (`BOOK_EVERY`), one at a time, and answers at once with the books Zeal holds; a node with
  none yet is waiting. Only the latest book report's nodes are fetched, so a book view of
  another network fetches nothing for the one closed before it. A failed fetch (a timeout, an
  answer over 4 MiB, a bad body) also waits 5 minutes, and the last good book is shown with
  the failure until it is 10 minutes old; a book dropped 10 minutes after the last book view
  takes its failure with it. A book's age and the wait for its next fetch run on one clock, the
  monotonic one, which stops while Linux and macOS sleep: a wake does not hide a book before
  its next fetch is due, and the book shows the time it was fetched.
- **What.** `getnodeaddresses [0, null, true]`, every entry with `verbose`. Zeal learns what
  the node does from its answers, once per run:
  - every entry has a `connection_state`: the full book;
  - an entry lacks one: the node ignored `verbose` and listed the set it gossips;
  - `-8`: zebrad refuses `verbose` without RPC authentication
    ([What `verbose` exposes](#what-verbose-exposes)), so Zeal asks again at once with `[0]`;
  - `-32601`: no such method (every zebrad release so far, Zakura), so Zeal does not ask again;
  - an empty answer decides nothing, and the node stays waiting.

  A run that ignored or refused `verbose` is asked `[0]` from then on; a restart asks afresh.

Zeal reads each entry's address, state, `inbound` flag, times and user agent. A node without
the method has no book view: Zeal does not read its peer cache file instead.

## Comparing nodes

A report comes from PeerWatch's memory and asks no node. Overlap is keyed by IP, since an
inbound peer connects from an ephemeral port; a chip change narrows the report's membership
patterns to the chosen nodes exactly, with no new report. With a state picked, an IP is in a
node's set when any of its entries is in that state. Implementations and agents count each IP
once, from its entry with the newest `last_response` that has an agent, whatever that entry's
state, so both name the same agent for an IP and a peer with thousands of inbound book entries
counts once. A report carries numbers, plus for the desktop the largest groups' prefixes and
each node's 5 most common agents; never an IP.

## The map card

The first card under the controls draws the report's sets on a world map
([MAP.md](MAP.md)) in the Equal Earth projection, which keeps areas true so dots compare fairly
across latitudes: a dot per 1° cell, of radius min(2 + 1.2·√n, 10) for n entries, one SVG path
per layer in the theme's colours, over Natural Earth's land. It fetches no map tiles.

- **Layers.** Connected peers are solid dots. Book entries seen within 24 hours are solid dots,
  and older ones, or with no time, fainter outlined dots. While Network crawling is on, the
  reachable nodes are rings, and the blocks of the page's range are hatched bubbles at the place
  of the node that announced each first, sized by the blocks there, each while its toggle is on.
  The chips narrow each count's nodes as they narrow Overlap's rows.
- **The newest block.** The newest placed block gets a circle that grows and fades once in
  1.2 s, then a ring that stays until the next one. When the system asks for reduced motion,
  or the block was first announced more than a minute before the map draws it (the tab opened,
  or the layer turned on, later), only the ring is drawn.
- **Legend.** Each layer's entries of the nodes the chips choose; "not placed" and "more not
  drawn" count every compared node's, whatever the chips. An entry is not placed before a
  table, at an address that is not public, or with no row in the table.
  Clicking an age bucket hides it until clicked again. The reachable nodes count every one the
  crawl found, and the block origins every block of the range, each with those not placed in
  brackets: "reachable nodes 114 (114 not placed)" before a table.
- **Toggles.** Reachable nodes and Block origins, both on whenever the tab opens. While Network
  crawling is off both are disabled, and the card says "Turn on Network crawling in Zeal settings";
  on Testnet, which is never crawled, it says "Network crawling covers Mainnet only".
- **Hover.** The pointer picks the nearest dot within 10 px; the tooltip names the countries of
  its layers shown, and its entries in each, a bubble's blocks among them ("connected peers:
  1").
- **GeoIP.** Before any table the card is one row: **Show peers on a map** · "downloads
  84 MB", whose tooltip says "Downloads DB-IP City Lite once (84 MB, CC BY 4.0). Addresses are
  looked up where Zeal runs and are never sent anywhere." That click is the only way the
  download starts; a website viewer, who has no such button, sees "Map: no GeoIP database
  yet". While it runs,
  the card shows its progress with Cancel and asks for the report every 5 s until the table is
  built ("Preparing the map (a few seconds)"). A failure names its kind, with Retry, and a table
  installed before stays in use under it. Once a newer month is out, **Update** offers it.
- **The crawl.** "Crawling: first pass, n found" until the first reprobes, 6 hours after
  crawling started; "Paused: daily budget, resumes at 00:00 UTC"; "Paused: waiting for a
  running Mainnet node's peer list" (no own Mainnet node runs with a peer list); "Waiting: the
  own nodes are building their peer sets" (the first pass's hold); and "Listening to k of E
  eligible". A table with nothing to place says "No peers to place yet".
- **Footer.** The attribution, whose DB-IP and CC BY 4.0 open in the browser; the month of the
  table in use; and while crawling, its cost: today's bytes in and out against the 100 MB daily
  budget ("2.5 MB in, 600.0 kB out today (budget 100 MB)"), the probe and listener connections
  open, and since crawling started the P2P thread's CPU share, dials an hour, and the requests
  nodes sent it.

While the tab is shown, every report it asks for carries the map; the nodes are asked nothing
more. While Block origins is on, the card also asks `get_origins` every 10 s for the blocks
added since its last answer, which Origins answers from memory ([MAP.md](MAP.md#block-origins));
it holds at most 1,000, and asks for all of them again when it is turned on or the page is shown
again. Of a run of failed asks, only the first shows in the error banner, as for the report's.

### The block list

Under the map, while Block origins is on, the page's range (15 min, 1 h, 4 h, or All: every
block held) sets which blocks show, the last 10 of them by first announcement, newest first:

| Column | What |
|---|---|
| Height | The block's height; blank for a block too large to read |
| Age | Since its first announcement |
| Tag | The pool tag from its coinbase, shown as text, never as markup: "untagged" when there is none, "too large to read", or blank when no coinbase text could be read |
| Template | Zebra or Zakura, from the mark in its coinbase |
| First announced in | The country of the node that announced it first; blank when it has no place |
| Lead | How long before the next connection announced it; blank when only one did |
| Heard from | k of n: how many of the listener's open connections announced it |

A row's title is its caption: "First announced by a node in {country}. Lead {ms}; heard from {k}
of {n} sampled nodes. One vantage point." With no block in the range the list says "Waiting for
the next block". Its footer gives the first sightings by the announcer's implementation since
crawling started ("First heard from: Zakura 69 %, Zebra 31 %"), so the lean towards nearby nodes
can be read, then one line, "Where blocks first reached this computer, not where they were
mined", whose tooltip holds the captions of [MAP.md](MAP.md#block-origins).

### The Network crawling setting

Settings › Behaviour has **Network crawling**, off by default and saved with the form, as the
tray setting is. Its text says what turning it on does, with the networks it would crawl now
filled in: "On Mainnet" while an own node runs there, else "On Mainnet, once one of your nodes
runs there" (Testnet is never crawled). It names the connections, the typical and the most
bytes a day, Zeal's user agent `/Zeal:x.y.z/` with this version, and that every reachable node
sees this computer's public IP and that an operator who blocks Zeal blocks the own nodes on this
IP too. While crawling is on and the page is shown, it also shows the crawler's cost, the line
of the map's footer (today's bytes against the daily budget, the rest since crawling started),
from Mainnet's connected report once a minute: PeerWatch answers that report from memory, so no
node is asked.

## The map

With `map` in its query, a report also places its sets on the world map
([MAP.md](MAP.md)), from the same sets as Overlap: the chosen network's first 8 Running nodes,
their connected peers or their book entries in the state row's state.

- **Where.** Once a GeoIP table is installed ([MAP.md](MAP.md#geoip)), PeerWatch looks up each
  new list and book on a blocking thread, one job at a time, and keeps a 2-byte place beside
  each entry; when the table changes, one job places them all again. Lookups read the table on
  this computer, and an address that is not public is never looked up. Before any table, and
  until a new list or book is placed (a few milliseconds), its IPs count as not placed.
- **When last seen.** A connected peer is seen now. A book entry is seen within 24 hours when
  its `last_response` is at most a day before the report, and older otherwise, also with no time
  or one more than 10 minutes after the fetch.
- **What it counts.** Each IP once, at its 1° cell and country, under the mask of the nodes
  whose sets hold it and the newest age of its entries: counts per place, mask and age, the
  2,048 largest first, with the IPs of the counts left out and those with no place. It carries
  the GeoIP job's state and the month of the table in use. No IP, prefix or agent.
- **Cost.** A map book view fetches books as any book view does, so the fetch cadence is the
  same. Places take 2 bytes per entry: at most 96 KB for 8 nodes' lists (1,000 peers each) and
  full books (5,000 entries each).

### Handshakes

The metrics page also carries each node's TCP handshakes, which the poller reads before it keeps
the families the UI reads, so none of them rides the tick but their sums:

- **Turned away** (`MetricsSnapshot::turned_away`): the failed handshakes of
  `zcash_net_peer_handshake_failures_total{reason}`, as `[obsolete version, timeout, other]`. A
  reason counts as obsolete or timeout only when it is exactly `obsolete_version` or `timeout`;
  every other reason, known or not, is other. A reason is never stored or shown as text, each
  sum stops at 4,294,967,295, and a sample that is not a count drops the three. The page's
  family reaches the Dashboard as its total only.
- **Handshake time** (`MetricsSnapshot::handshake`): the `_sum` seconds and `_count` of
  `zcash_net_peer_handshake_duration_seconds{result="success"}`. zebrad 7.2 exports it as a
  histogram with buckets, Zakura as a summary; neither reaches the tick. A sum that is not finite
  and at least 0 drops the pair.
- **Without them** a page counts 0 of each: zebrad shows a family only after its first event.

Both are lifetime counters in each node's history, on its 10-minute rows only (`ht` and `hs`,
[History on disk](RESOURCES.md#history-on-disk)). The status document's `peer_set` shows their
rise over the last 24 h: `turned_away_24h`, and `handshake_ms_24h`, the mean ms of the day's
successful handshakes ([ALERTS.md](ALERTS.md#status-document)), both `null` for a day after the
node's network changes, since its rows from before counted the other network's. They are TCP
only: Zakura counts its QUIC (P2P v2) connections apart.

## What the data can and cannot say

- **zebrad's `getpeerinfo`** lists the peers that answered within 119 s: a departure shows up
  to about 2 minutes late, a quick reconnect to the same address is not seen, and a connection
  shorter than the minute between polls may be missed, so churn counts are lower bounds.
- **Zakura's `getpeerinfo`** lists its connections that carry legacy handshake data: legacy ones,
  and native ones upgraded from a legacy handshake. Overlap says how many P2P v2 connections
  the node has, since the others are not listed.
- **Book states**, as zebrad names them:
  - **connected**: a handshake succeeded and nothing failed since, not "connected now". Zeal
    splits it into **live** (a message within 119 s of its fetch, as zebrad's gauge counts) and
    **stale**; zebrad answers from a snapshot up to 30 s old, so the split can be 30 s off.
  - **connecting**: an outbound attempt has started.
  - **never connected**: learnt from the DNS seeders, the config, the peer cache, `addnode`,
    gossip or a peer's handshake, and never tried.
  - **failed**: the last attempt failed or a connection closed. zebrad records every closed
    connection as a failure, inbound ones included, so disconnected inbound peers are failed.
  - **unknown**: a state Zeal does not know, or a connected entry whose last message is more
    than 10 minutes after Zeal's fetch.
- **Inbound** is a flag, not a state: an inbound connection created the entry, so its port is
  the remote's ephemeral one, and port shares leave such entries out. zebrad also keeps an
  inbound peer's IP with the port it advertised, as an entry that is not inbound, so inbound
  counts and shares are lower bounds.
- **Times.** Zeal keeps one time per entry, `last_response`, zebrad's own clock at the peer's
  last message, which splits live from stale and picks an IP's agent. A `last_response` over 10
  minutes after Zeal's fetch is kept out of both. The other times of a verbose entry, the
  last-seen time a peer claimed and zebrad's attempt and failure times, are not read.
- **The gossiped set**, listed by a node that refuses or ignores `verbose`, is what zebrad
  gossips: entries active in the last 3 hours, and its listener, without those inbound
  connections created, with rounded times and no states, so it takes part under All only.
- **Not in a book:** banned groups, which a ban removes, and the entries evicted when the book
  is full, so many short inbound connections can crowd it.
- **One connection per IP.** Nodes on one machine share its public IP, and Zebra and Zakura
  peers keep one connection per IP by default (zcashd peers have no such limit). So nodes on one
  machine rarely share a connected Zebra-family peer: compare their books instead.
- **Versions.** The Dashboard's peer version is the negotiated one for zebrad, and the one the
  peer advertised for Zakura.

## Alerts

Zeal's alert rules read PeerWatch's samples ([ALERTS.md](ALERTS.md#peer-sets)): NO OUTBOUND
when a Running node has had no outbound peer for 10 minutes, CONCENTRATED when half or more of
a Mainnet node's 8 or more outbound peers have been in one group for 30 minutes, and
UNREACHABLE when a node and every other Running node on its network have had no inbound peer
in 6 hours, counted from the last inbound peer of any of them, one that has stopped or
restarted since too. For the second, each sample counts the outbound peers in their largest
group, as Diversity groups them (an IPv4-mapped address as IPv4); like the rest of the sample,
that count stays in memory. A sample from a run that ended, a stale one or one over 5 minutes
old is not read as 0 peers, and a Zakura with P2P v2 connections is left out, since its list
does not show them.

Each sample also carries its list's ping times, for perf's records ([PERF.md](PERF.md#records)):
`rtt_ms`, the median and 90th percentile of the peers' `pingtime` in ms (a peer without one, or
with a negative one, is skipped; a time past 65,535 ms counts as that), and `ping_stalled`, the
peers whose `pingwait` is over 10 s, since a ping nobody answers never enters the times.

The status document ([ALERTS.md](ALERTS.md#status-document)) carries each node's counts too:
`peer_set` (inbound, outbound, the largest group's outbound peers, peers that joined and left in
the last 24 h, whether it is reachable, its handshakes (above) and the sample's `rtt_ms` and
`ping_stalled`) and `book` (its address book's gauges by state). The joins and departures, like
the handshakes, are `null` for a day after the node's network changes.
Never an address, a user agent or a book. The Peers page asks for the document without its
alerts (`get_status_doc`) with the history, once a minute while it is shown, for Churn's
caption.

## What `verbose` exposes

The full book is the node's peer history: past inbound peers' IPs and the ports they connected
from, the addresses it dialled with the times of its attempts and failures, and the user agents
and protocol versions peers sent (zebrad keeps only their letters, digits and ` .-/:`). So
zebrad answers `verbose` only when its RPC has authentication. Without it the call gets `-8`,
"verbose needs RPC authentication: set rpc.enable_cookie_auth, or rpc.rpc_user with
rpc.rpc_password_file", while the default answer still works: Zeal shows the gossiped set and
says "X refuses verbose because its RPC has no authentication". The nodes Zeal starts always
have cookie authentication, a managed key that config edits cannot turn off.

## What Zeal keeps

These rules cover the IPs and user agents Zeal reads with `getpeerinfo` and `getnodeaddresses`.

- **Memory only.** They stay in PeerWatch's memory: each node's latest list until its run ends
  or three polls in a row fail, and its latest book, which goes 10 minutes after a book view,
  on the desktop or the website, last asked (`BOOK_KEEP`), each with its places. A book never enters PeerWatch's published samples. For
  Network crawling, PeerWatch also hands the crawler, in memory, Mainnet's own nodes: their
  highest protocol version and tip, the IPs their lists hold, their outbound peers, and the
  fewest outbound peers one of them lists ([MAP.md](MAP.md#network-crawling)); their `Debug`
  prints counts only.
- **No disk.** Zeal writes none of them to disk. History rows store counts only: each node's
  joins and departures as lifetime counters, and its gauges by state, on the minute rows (kept
  31 days) and the 10-minute rows (2 years) ([History on disk](RESOURCES.md#history-on-disk)).
- **No logs.** Errors are logged by kind only, a panic in the code that reads an answer logs no
  message, and the types that hold an IP or an agent print neither in their `Debug` output.
- **Counts for the rest of Zeal.** PeerWatch's published samples are counts only: no IP,
  group prefix, agent or book. The one thing it publishes with IPs is Mainnet's own
  nodes (`OwnNet`), which it hands in memory to the crawler alone (Memory only, above), with no
  protocol version while a Running Mainnet node has no list, so the crawler waits. The
  website shows the same interface as the desktop, peer IPs included, to signed-in users only
  ([WEB.md](WEB.md#privacy-who-sees-what)). The map's layer holds 1° cells, country codes and counts only.

A node's own output is another matter. zebrad logs peer addresses at its default level, for
example when an outbound connection fails, and Zeal keeps that output in the node's `zebrad.log`
and puts its last 200 lines in **Copy diagnostics**
([TROUBLESHOOTING.md](TROUBLESHOOTING.md)); the node's peer cache file, in its data directory,
lists addresses too. Read a diagnostics text before you post it in public.

Answers are untrusted: bodies are capped (1 MiB, or 4 MiB for a book) and so are lists (1,000
peers, 5,000 book entries); unusable addresses are dropped; agents are mapped to printable ASCII
(`?` for the rest, so bidi and zero-width characters cannot disguise one) and cut to 256 bytes,
one per IP and 256 per book. Diversity shows what was left out (`dropped N`).
