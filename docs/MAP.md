# The map

The Peers page's map places the own nodes' peers and address books, and, while Network crawling
is on, reachable nodes and block origins, at 1° cells (about 110 km). This page covers where
those places come from, and what Network crawling does.

**The land.** Natural Earth's 110 m land, version 5.1.2 (public domain): `ne_110m_land.geojson`
from the `v5.1.2` tag of [natural-earth-vector](https://github.com/nvkelso/natural-earth-vector).
[`scripts/land-path.py`](../scripts/land-path.py) projects it as the map projects a cell, in
Equal Earth over a 1000 × 487 view, to one path in whole pixels,
[`land.path`](../ui/src/pages/peers/land.path): 20.5 kB in the UI's wasm, 5.7 kB gzipped. The
map draws it with the theme's colours and fetches no tiles. To redraw it, run
`python3 -I scripts/land-path.py ne_110m_land.geojson > ui/src/pages/peers/land.path`.

## GeoIP

Zeal places an IP with DB-IP's IP to City Lite database, reduced to its own table of 1° cells and
countries ([`geo.rs`](../crates/launcher-core/src/geo.rs),
[`geo/table.rs`](../crates/launcher-core/src/geo/table.rs)). Every lookup reads that table on
this computer: no IP is sent to DB-IP or anyone else. An address that is not public (private,
loopback, link-local, documentation and the other special-purpose ranges) is never looked up.

**Source.** `https://download.db-ip.com/free/dbip-city-lite-YYYY-MM.csv.gz`, the CSV edition of
[IP to City Lite](https://db-ip.com/db/download/ip-to-city-lite). DB-IP publishes a month on its
1st, and its server keeps only this month's file and last month's. December 2026's file is
84.5 MB, and its table 41 MB. DB-IP calls Lite a subset "with reduced accuracy".

**Licence and attribution.** The database is licensed under
[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/), which asks for credit and a note of
the changes. Once a table is installed, the map card shows, on the desktop and the website
alike (before that the card is one row, "Show peers on a map · downloads 84 MB"):

> IP Geolocation by DB-IP (CC BY 4.0), reduced to 1° cells by Zeal · Land: Natural Earth

with "DB-IP" linked to <https://db-ip.com> and "CC BY 4.0" to the licence.

**When it is downloaded.** Only when asked: the first time the map is opened, and when an update
is asked for. Zeal makes no request in the background, except `zeal-headless` with `[map] geoip
= true`, which has no one to ask: it downloads the table when it has none and once the month
has turned, and a day after a failure ([HEADLESS.md](HEADLESS.md#config)).

- An update tries this UTC month, then last month, and skips a month that is not newer than the
  table in use.
- A 404 for this month while last month's table is installed is "not yet published" (DB-IP
  publishes during the 1st), and that table stays in use.
- Once the clock's month is past the table's, the map offers the newer month, within the hour
  while Zeal keeps running; Zeal never fetches it on its own.

**The download.** HTTPS only, and no redirect may leave HTTPS. It is refused past 160 MiB,
whether the server declares that size or sends it, or after 60 s with no byte, however long it
has gone on: a slow link that keeps sending finishes. Its progress shows every second, and
Cancel stops it and deletes the partial file. The file is then decompressed and checked row by
row ([SECURITY.md](SECURITY.md#untrusted-input)), in a few seconds. A failure names its kind
(network, not found, not yet published, too large, invalid file, or disk), and the table in use
stays.

**On disk.** `<app_local_data_dir>/zeal/geoip/` ([UNINSTALL.md](UNINSTALL.md)) holds public data
only, never a peer's address:

| File | What |
|---|---|
| `dbip-city-lite-YYYY-MM.zgeo` | The table in use, about 41 MB |
| `.download-YYYY-MM.csv.gz` | The download, while it runs and until its table is built |
| `.build-YYYY-MM.zgeo` | The table being built. It is synced, then renamed into place, so no table is written over or replaced while it is open |

After an update, the download and the older table are deleted. At start, Zeal deletes any
`.download-*` and `.build-*` file a quit or a crash left, and every table but the newest that
opens. With Zeal stopped, deleting the folder is safe: the map then asks to download again.

## Network crawling

While the Network crawling setting is on (Settings › Behaviour, off by default,
[PEERS.md](PEERS.md#the-network-crawling-setting)), Zeal finds the reachable Zcash nodes and
keeps a few long connections to them, to hear which node announces each new block first. The
rules below live in [`p2p/crawl.rs`](../crates/launcher-core/src/p2p/crawl.rs). Only
Mainnet is crawled and only IPv4 addresses are dialed; the own nodes' Testnet and IPv6 peers
still show on the map from the nodes' own lists.

**When it runs.** While the setting is on and an own node runs on Mainnet with a known protocol
version, which Zeal's `version` names, once every Running Mainnet node has a peer list: Zeal
must know their peers to leave them alone, so it waits for each node's first `getpeerinfo`
(within a minute of its start), and pauses while one has none, as after 3 failed polls in a row.
One thread, `zeal-p2p`, then runs every connection on its
own runtime, with one more thread, `zeal-p2p-dns`, for the DNS lookups
([`p2p.rs`](../crates/launcher-core/src/p2p.rs)). Its loop runs once a second: it follows the own
nodes, starts at most one connection, and closes the listener connections that are due. It
publishes the crawl's view, in 1° cells and counts with no IP, every 10 s and when the GeoIP
table changes. Its schedule keeps a monotonic clock, so a step of the system clock (an NTP or
VM resync) moves no due time; the UTC day of the daily budget, the times that answers claim and
the times shown follow the system clock. While it may not run, it dials nothing; the
listener connections close only for the daily budget, since a closed one rests its IP for
6 h and an own node restarting leaves its peer list empty for a poll or so.
Turning crawling off stops and joins the thread, and drops everything it found; only the counts
of Zeal's own P2P bytes, dials and requests stay. Off and on again, however quickly, starts a
fresh crawl.

**Where nodes come from.** The DNS seeders that Zebra's default config lists
(`dnsseed.str4d.xyz`, `dnsseed.z.cash`, `mainnet.seeder.shieldedinfra.net`,
`mainnet.seeder.zfnd.org` and `seeder.zec.rocks`, port 8233), asked through the system's resolver
when crawling starts and every 6 h, 30 s at most and 64 addresses at most from each; the `addr`
answers to Zeal's `getaddr`; and the own nodes' outbound peers, which count as reachable without
a probe since an own node completed a handshake with them, unless one rests (an own node's
connection does not end its rest). The table holds at most 10,000 entries, one per IPv4 address. When it is
full, a new entry replaces the untried entry with the oldest claimed time that never failed, or is
not added; a reachable, failed or resting entry is never replaced, so a full table keeps every
failure count and rest. An answer adds only ([SECURITY.md](SECURITY.md#untrusted-input)):

- dialable addresses ([`net.rs`](../crates/launcher-core/src/net.rs)) on port 8233 or 18233;
- entries whose claimed last contact is at most 3 h old, as Zebra gossips;
- at most 32 new entries per /16;
- no IP that an own node is connected to, and not this computer's public IP, as the last 2
  remotes named it in their `version`.

"Connected to" means listed in the node's `getpeerinfo`. A Zakura node leaves its P2P v2
(QUIC) peers out of that list, and no RPC of Zakura's names their addresses
(`getminermeshinfo` gives v2 node IDs only), so Zeal may probe such a peer, or hold a
listener connection to it, from the same IP as the Zakura node.

**Politeness.**

| Rule | Value |
|---|---|
| New connections | At most 1 a second, and at most 4 probes at a time |
| First pass | No dial until each Running Mainnet node lists 25 outbound peers (Zebra's initial peer set), or for 30 minutes after the crawl first saw one. While an own node builds its peer set, its dials and Zeal's from the same IP take each other's place at remotes, whose free inbound slots are few and which turn away an IP's second connection within 119 s. The wait is once a crawl: a node that restarts later does not hold it again |
| One IP | One connection at a time, and none within 150 s of the last one's end: Zebra and Zakura refuse a second inbound connection from an IP within 119 s of the first, by their clocks, and Zeal's may run a few % fast |
| Reprobes | A reachable node is probed again 6 h after its last handshake, and an open listener connection counts as one. A node stays reachable for 12 h |
| Order | A due reprobe, then a `getaddr`, then a DNS seed, then the untried or failed entry with the newest claimed time |
| Untried entries | At most 300 dials an hour to entries that never completed a handshake |
| Failures | After 3 failed dials in a row (at once, 1 h later, then 6 h later) the IP is dropped and rests 24 h, so no answer adds it again. A failed connect, a remote that is slow (to complete its handshake too), silent for 3 minutes or stops reading, or one that closes or resets a connection after the handshake is such a failure. A malformed frame, a passed byte budget, or a handshake the remote refuses, closes or resets after its first byte rests the IP 24 h at once: Zebra and Zakura refuse a handshake by closing the connection |
| Busy remotes | A remote that closes or resets the connection before its first byte turned this IP away when it accepted the connection, as Zebra and Zakura do while their inbound slots are full or within 119 s of this IP's last connection, and as zcashd does while it is full. It is tried again 10 and 30 minutes later, then 1, 3 and 6 hours later; after 6 such dials in a row, its IP rests 24 h. Busy dials and the other failed dials are counted apart, each in a row since the IP's last completed handshake, so neither moves the other's schedule |
| `getaddr` | At most 2 an hour, each to the reachable node asked longest ago, and each node at most once a day |
| Daily budget | 100 MB in and out from 00:00 UTC. Once it is spent, Zeal dials nothing and closes the listener until the next 00:00 UTC |

**The listener.** It keeps k = min(8, ⌈N/8⌉, E) connections for N reachable nodes and E eligible
/16s. A node is eligible when it is current (within 1,000 blocks of the own tip), Zeal probed it
itself, no own node is connected to it, its last contact ended over 150 s ago and it is not
resting; the sample takes at most one node per /16, picked uniformly at random. A probe that
completes its handshake with a node that would be eligible but for those 150 s, while the sample
is short of k, stays open as a listener connection instead (after its `addr` dump, if it asked
for one): in Zeal's Mainnet evidence runs most nodes turned most dials away before their first
byte, so a probe that got in holds a slot that a dial 150 s later would seldom find. Each connection lasts a random 60 to
110 minutes, and its IP then rests 6 h from the sample, as it does after a listener connection
that failed or was turned away: the listener dials an IP at most once in 6 h, since a nearly full
remote may let a probe in and then turn the next dial away. A connection to an IP that an own
node connects to closes at once.

**First sightings.** For each block hash, the crawler keeps the time of its first announcement,
the place and implementation of the node that made it, the lead over the next connection that
announced it, and how many connections announced it. A connection times at most 6 distinct
hashes a minute, ignoring later ones while it stays open, and each hash once. At most 256 hashes
are kept, each for 10 minutes, the oldest dropped first. 10 s after the first announcement, the
sighting goes to the [block origins](#block-origins) with no IP.

**What it costs.** The thread reads its own CPU clock every 10 s (`clock_gettime` with
`CLOCK_THREAD_CPUTIME_ID` on Linux and macOS, `GetThreadTimes` on Windows), and the connections
count their bytes in and out, their dials, the connections open, and the `getheaders`,
`getblocks` and `getdata` that remotes asked. The map shows the day's bytes against the daily
budget (from 00:00 UTC, or from the crawl's start on its first day), the rest since crawling
started, and whether the budget paused it. The thread is part of Zeal's process, so Zeal's own
row holds its CPU and memory too, and the history files its bytes in and out as that row's `ni`
and `no` ([RESOURCES.md](RESOURCES.md#zeals-own-row)). The estimates are in
[RESOURCES.md](RESOURCES.md#what-network-crawling-costs).

### Memory only

The table, the sample, the sightings and the crawl's limits live in the `zeal-p2p` thread's
memory. None of them is written to disk, and turning crawling off, or quitting Zeal, drops them.

- **Logs.** No log line holds a peer's IP or user agent, at any level. A peer's address prints
  its family only, the types that hold addresses (the crawl, the own nodes' `OwnNet`, a
  connection, a probe's result) print counts, and errors are logged by their kind.
- **Panics.** A message is parsed under `panics::catch_expected`: a body that breaks the parser
  counts as a malformed frame, and the panic's message, which could hold the peer's bytes, goes
  nowhere. On any thread named `zeal-p2p*`, Zeal's panic hook logs only where a panic happened,
  never its message, and prints nothing
  ([`panics.rs`](../crates/launcher-core/src/panics.rs)). A panic that ends the `zeal-p2p`
  thread clears the view, counts as one of Zeal's restarts (ZEAL ERROR, [ALERTS.md](ALERTS.md)),
  and the crawl starts afresh 5 minutes later while the setting is on.
- **Core dumps (Linux).** When crawling first starts, Zeal marks its process as not dumpable
  (`prctl(PR_SET_DUMPABLE, 0)`), so the kernel writes no core file of it and systemd-coredump
  stores none. The flag stays until Zeal quits: after crawling stops, the memory it freed can
  still hold its results until it is reused. The nodes Zeal starts can still dump theirs, since
  `execve` resets the flag. The flag also gives Zeal's `/proc/<pid>` files to root, so other
  programs of the same user cannot read the private ones or attach a debugger to Zeal until it
  restarts. Zeal's own row on the Resources page reads its disk I/O from `getrusage` instead of
  `/proc/self/io` ([RESOURCES.md](RESOURCES.md#zeals-own-row)).

What it does not cover: the system may write Zeal's memory to swap or to a hibernation image,
and on macOS and Windows a crash report or a dump may hold it. The window's web view is another
process (on Linux WebKitGTK's `WebKitWebProcess`), which the flag does not cover and which can
dump core: it holds what the map shows, the cells, counts, block list and pool tags, never an
IP. Zeal neither locks its memory nor turns those off.

### What Zeal sends

Each connection, a probe or one of the listener's, is one task
([`p2p/conn.rs`](../crates/launcher-core/src/p2p/conn.rs)). An operator can recognise Zeal by its
`version`: the user agent `/Zeal:x.y.z/`, services 0 and relay 0, the sender's address `[::]:0`
(which Zebra never dials or gossips), the highest protocol version of the own nodes on the network
and their highest tip as its start height.

- **Handshake.** Zeal connects within 3 s and sends its `version` at once. The remote's `version`,
  Zeal's `verack` and the remote's `verack` must all come within 3 s; a late handshake is a slow
  remote, tried again. Anything else in their place ends the connection.
- **Probe.** When a `getaddr` is due, Zeal sends one and waits for a real dump, 10 s at most from
  the send, so a probe lasts 16 s at most: more than one entry, or one that is not the node
  itself, answering meanwhile as the listener does.
  Then, or right after the handshake when no `getaddr` is due, it closes, unless the listener keeps
  it ([The listener](#network-crawling)), from then on as a listener connection with the listener's
  limits. A node that closes or resets the connection during that wait still completed its
  handshake, so the probe keeps it with no dump; a probe whose wait ended without a whole dump is
  never kept.
- **Listener.** The connection stays open and Zeal answers:

  | The remote sends | Zeal answers |
  |---|---|
  | `ping` | `pong` with its nonce, at once |
  | `getaddr` | an empty `addr` |
  | `mempool` | an empty `inv` |
  | `getheaders` | an empty `headers`, which Zebra and Zakura take as a full answer |
  | `getdata` | `notfound` for the same entries, at most 1,000 |
  | `getblocks` | nothing: no empty answer satisfies it, so the node waits for its own timeout |
  | `inv` | nothing; with one or two block entries, it is timed as a sighting (above) |
  | a second `version` | it closes the connection |
  | anything else | nothing |

  `getheaders`, `getblocks` and `getdata` are counted, as are Zeal's P2P bytes, dials and open
  connections; the counts hold no address. Answering pings at once lets a Zakura count Zeal among
  the 32 to 64 peers it tells about a new block first, picked mostly by the lowest latency, so a
  listener connection can take one such seat from a peer that would relay the block: at most one
  per remote.

**Never sent:** `inv`, `addr` or `headers` with entries, `getdata`, `getblocks`, `getheaders`,
`tx`, `block`, `sendcmpct`, or a second `version`. Zeal relays nothing.

**When a connection closes.** A listener connection closes at its age (60 to 110 minutes), after
3 minutes with no message, when a write takes over 10 s, when a message is not complete 30 s after
its first byte, or past 4 MiB in and out in an hour. A probe has the same limits and closes past
4 MiB in all. A frame the codec refuses also closes the connection
([SECURITY.md](SECURITY.md#untrusted-input)), and each close is kept by its kind only.

## Block origins

Each first sighting goes to Origins ([`origins.rs`](../crates/launcher-core/src/origins.rs)), on
Zeal's main runtime, which confirms the block on an own node and reads its pool tag there. A
sighting holds no IP: only the place and the implementation of the node that announced it first,
the time, the lead and how many of the open listener connections announced it. Origins asks for
one block at a time:

- **Which node.** One of the network's Running own nodes at the tip (as the herd judges it:
  within a block of the node's own estimate, or 99.99 % verified) and within 2 blocks of the
  highest of them; the first byte of the block's hash, modulo their count, picks it, which
  spreads the calls. While every own node there still syncs, none has the new block, so the
  sighting is skipped with no call.
- **The call.** `getblock <hash> 2`, under the 1 MiB cap of every call but the address book's.
  Zeal keeps the height, the confirmations and the first transaction, and skips the others
  unread. An answer for another hash, or with a height that is not a u32, is refused.
- **Best chain.** Zebra and Zakura look a hash up on their best chain only, so a block the own
  node holds only off that chain (an orphan) answers "not found", as one it does not have yet
  does: it is asked for again, then counts as skipped (below), not as stale. A block with −1
  confirmations, which only a reorganization between the node's reads gives, counts as stale
  and is not kept, so `stale` is rare and is not a count of orphans.
- **Too large.** A block whose answer passes 1 MiB keeps its place, with the tag "too large to
  read" and height 0. No other call is made for it.
- **Not found.** After an RPC error, such as a block the node does not have yet, the block is
  asked for once more 20 s later, and then counts as skipped, as after any other failure.
- **Rate.** The bucket holds 6 calls and gets one back every 10 s: 6 at once, then
  one every 10 s, so at most 11 in any one minute and 6 a minute sustained, a second call for a
  block included. A hash that only one of several open connections announced takes one only
  while 4 or more are left, so a node announcing made-up hashes cannot starve real blocks, which
  several connections announce. A block with no node to ask or no call left is skipped.
- **Kept.** One block per hash, at most 1,000 (Mainnet's, the one network crawled), newest first, with the counts of the
  skipped and the stale blocks and of the first sightings by the announcer's implementation
  (Zebra, Zakura, zcashd, other). `get_origins` answers from Origins' view, with the blocks added
  since the caller's last answer, and never waits on a node.

Origins' blocks live in Zeal's memory, never on disk or in a log. Turning crawling off, or
quitting Zeal, drops them, with the counts and the blocks due to be asked again; turned on
again, however quickly, Origins starts empty.

**Pool tags.** A tag is the text the miner put in the block's coinbase:

- In a v4 or v5 block, the first input's `coinbase` script, without its leading push of the
  height (OP_1 to OP_16, or a push of 1 to 5 bytes), and without the opcode of a single push that
  holds the rest, as Zebra and Zakura build it. In a v7 block, the coinbase bundle's
  `coinbaseData`.
- Hex over 256 characters gets no tag: a coinbase script holds 100 bytes at most.
- 🦓 marks a block built from a Zebra template, and 🌸 one from a Zakura template.
- Only printable ASCII is kept. Every other byte, bidi and control characters included, becomes a
  space; spaces collapse, the ": " after a mark goes, and the first 32 characters stay. Nothing
  left is "untagged". A tag is shown as text, never as markup, and never logged.

**Accuracy.** The block list under the map ([PEERS.md](PEERS.md#the-block-list)) shows one
line, "Where blocks first reached this computer, not where they were mined", whose tooltip
holds these captions; the one for a block is its row's title:

- "Where blocks entered the network as seen from this computer, not where they were mined. Pools
  publish through gateways, often in data centres, and may run several."
- For a block: "First announced by a node in {country}. Lead {ms}; heard from {k} of {n} sampled
  nodes. One vantage point."
- "Zakura nodes tell their nearest peers first, so blocks tend to appear first from nodes near
  this computer."
- "Pool names come from the miner's own coinbase text and can be faked. 'Untagged' does not mean
  solo."
- "Some blocks travel on paths Zeal cannot see (compact relay, Zakura P2P v2), so they may first
  appear from a relay."
- "Kept in memory only, and reset when crawling turns off or Zeal restarts. Transaction
  announcements are never timed or recorded."

Behind them: DB-IP Lite places most addresses at a city and some only at a country. A Zakura
tells a first group of 32 to 64 peers, picked mostly by the lowest latency, 500 ms before the
rest, so first sightings lean towards nodes near this computer, and, for Zakura remotes far from
it, towards Zebra relays. The listener samples only the reachable nodes that no own node is
connected to, never the own nodes' peers.
