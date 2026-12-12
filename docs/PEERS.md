# Peers

What Zeal learns about each node's peers, how often it asks, and what it keeps.

## The background poll

PeerWatch (`crates/launcher-core/src/peers.rs`) asks every Running node for its connected
peers with `getpeerinfo` once a minute (`PEERS_EVERY` in `launcher_types::peers`), on the
desktop and in headless alike. Each node's first poll comes a share of the minute after it
turns Running, taken from a hash of its id, so several nodes are not asked at the same moment.
At most one call per node is in flight, and it goes through the run's own RPC client, so it
counts on the node's request counter like every other call.

That is one request a minute per Running node, so the request budget is ≤17 a minute while a
node syncs and ≤12 once it is synced, for every node, the one on screen included
([RESOURCES.md](RESOURCES.md#what-the-monitoring-costs-zeal)). The Dashboard's peer table
(`get_node_peers`) reads PeerWatch's latest list and asks the node nothing, so its ping and
last-seen values can be up to a minute old.

From one list to the next, PeerWatch counts the peers that joined and left, inbound and
outbound apart:

- A run's first list counts no joins: those peers came before Zeal looked.
- A failed poll keeps the last list. After three failures in a row the counts are marked stale
  and the list is dropped, and the next good list again counts no joins. The Dashboard then
  shows the failure's kind (a timeout, an RPC error code, an answer too large) instead of the
  list.
- A node that stops, restarts or is removed drops its list without counting departures.

## What `getpeerinfo` lists

- **zebrad** lists its recently live peers: those that answered within the last 119 s. A
  departure therefore shows up to about two minutes late, a reconnect to the same address
  inside that window is not seen, and a connection shorter than the minute between polls may
  be missed. Join and departure counts are lower bounds.
- **Zakura** lists its active connections that carry legacy handshake data: legacy
  connections, and native ones upgraded from a legacy handshake. Its other P2P v2 connections
  are not listed.
- The `version` field is the negotiated version for zebrad and the version the peer
  advertised for Zakura.

## Comparing nodes

`get_peers` compares the connected sets of a network's Running nodes, the first 8 in the node
list's order, from PeerWatch's latest lists: a connected report asks no node, and a book report
starts the fetches that are due ([Address books](#address-books)). Its answer is a
`PeersReport` (`launcher_types::peers`).

- **Overlap, keyed by IP.** Each IP gets a mask of the nodes whose lists hold it, and the report
  counts the IPs of each mask, most first; the counts add up to the union of the sets. Ports
  are left out, since an inbound peer connects from an ephemeral port. Comparing fewer of the
  nodes narrows each mask to them (`project`), exactly and without a new report. A report
  lists no IP.
- **Counts per node, numbers only.** Entries (one per address and port), IPv4 and IPv6,
  inbound, and outbound entries on the network's own port (8233, or 18233 on Testnet); an
  inbound entry's port is the remote's, so it is not counted there. Groups are an IPv4
  address's /16 and an IPv6 address's /32: how many, the 10 largest and the rest.
  Implementations (Zebra, Zakura, zcashd as `MagicBean`, other: the user agent's prefix, as
  zebrad's own metrics tell them apart) count each IP once, from its newest entry that has an
  agent, so a peer with several connections counts once. Protocol versions are not counted.
  Each node also carries its connected peers in and out while it has a list, in either set.
- **Desktop detail.** The largest groups' prefixes and each node's 5 most common user agents.

A node with no list (before its run's first good poll, or after three failed polls in a row)
is in the report as waiting, with the failure if there is one, and no counts: its inbound
entries are unknown, not 0, and its last list's drops are not shown. Each node's sample
carries the same counts, which the website will serve; it never gets IPs, prefixes or agents.

**One connection per IP.** Nodes on one machine share its public IP, and Zebra and Zakura
peers keep one connection per IP by default (zcashd peers have no such limit). So nodes on one
machine rarely share a Zebra or Zakura peer, and a low overlap of their connected sets does not
mean they see different networks.

## Address books

While the desktop shows a book view, `get_peers` with `set: book` compares the nodes' address
books instead, read with `getnodeaddresses`, which Zebra PR #12847 adds (not yet released).
Headless and the website never read a book.

- **When.** Each such ask starts a fetch for every node it compares whose last fetch is 5
  minutes old (`BOOK_EVERY`), one fetch at a time across all nodes, and answers at once with
  the books Zeal holds; a node with none yet is waiting. A failed fetch (a timeout,
  an answer over 4 MiB, a body that does not decode) also waits 5 minutes, and the last good
  book is shown until it is 10 minutes old, with the failure.
- **What is asked.** `getnodeaddresses [0, null, true]`, every entry with `verbose`. What the
  node does is learnt from its answers, once per run, so a restarted node is asked afresh:
  - every entry has a `connection_state`: the full book;
  - an entry lacks one: the node ignored `verbose` (its method takes only bitcoind's two
    parameters) and listed the set it gossips, so it is asked `[0]` from then on;
  - `-8`: zebrad refuses `verbose` when its RPC has no authentication, so it is asked again
    at once with `[0]`, and with `[0]` from then on;
  - `-32601`: the node has no such method (zebrad 7.3.0 and older, Zakura), so it is not asked
    again, and its book shows as unavailable;
  - an empty answer decides nothing, so until one of these shows what the node does it is
    not kept as a book and the node stays waiting; the next fetch asks with `verbose` again.

### The full book

Every entry zebrad keeps, at most 5,000. Zeal reads each entry's address, state, `inbound`
flag, times (`last_response`, `untrusted_last_seen`, `last_attempt`, `last_failure`) and user
agent; `time`, `services`, `network`, `source` and `version` are not read. The
states, as `BookState` names them:

- **live** and **stale**: zebrad's `connected`, a handshake that succeeded with nothing failed
  since. That is not "connected now". Zeal calls an entry live when its last message came
  within 119 s of Zeal's fetch, as zebrad's own gauge does, and stale otherwise. zebrad answers
  from a snapshot up to 30 s old, so the split can be up to 30 s off.
- **pending**: `connecting`, an outbound attempt has started.
- **new**: `never_connected`, learnt from the seeders, the config, the peer cache, `addnode`,
  gossip or a peer's handshake, and never tried.
- **failed**: the last attempt failed or a connection closed. zebrad records every closed
  connection as a failure, inbound ones included, so disconnected inbound peers are failed.
- **other**: a state Zeal does not know, or a connected entry whose last message is more than
  10 minutes after Zeal's fetch. Such a "future" time is kept out of every age.

**Inbound** is a flag, not a state: an inbound connection created the entry, so its port is
the remote's ephemeral one. zebrad also keeps an inbound peer's IP with the port it
advertised, as a new entry that is not inbound, so inbound counts are lower bounds.
`untrusted_last_seen` is what a gossiping peer claimed, or zebrad's own time at an inbound
handshake, and is untrusted.

A report counts each full book by state and direction (`BookCounts`), and can keep one state:
an IP is in a node's set when any of its entries is in that state. Implementations and agents
count each IP once, from its entry in the set with the newest `last_response`, so an
IP with thousands of inbound entries counts once. Its agent is the one the IP keeps (below),
whichever of its entries the state keeps.

### The gossiped set

The default answer is what zebrad gossips to its peers: entries active in the last 3 hours,
without those that inbound connections created, with rounded times and no states. A node that
lists only this set takes part in a book report under all states only, marked as refused or
ignored.

### What `verbose` exposes

The full book is the node's peer history: past inbound peers' IPs and source ports, the
addresses it dialled and when they failed, and the user agents peers sent (zebrad keeps only
their letters, digits and ` .-/:`). zebrad answers it to an authenticated RPC caller only; the
nodes Zeal starts always use cookie authentication.

## The Peers page

While the Peers tab is on screen in a visible window it asks for a report and for the history
once a minute. A change of set or state asks for the report alone, since the history is the
same for every set, and a range change for the history alone. The first ask for the history
reads every column of the range; each later one passes `since`, the time of the newest row the
page holds, and the columns of the answer replace the page's from the column holding it. Only
a history read whole for the same range and nodes is followed this way: after a change whose
whole read failed, the page reads all of it again. When the answer's column width or nodes
differ from the page's (All's width grows with the history), the page asks for all of it again.

### Makeup

Each compared node's address book by state:

- **Now:** a bar from 0 to 5,000, the most entries a book holds, with a tick at the cap. Its
  segments are live (solid), stale (light), pending (outline), new (dots) and failed (hatch),
  with the counts beneath. The bar shows the node's `candidate_set_*` gauges from its metrics
  page, in either set: a full book's counts are not drawn. A node without metrics says "Needs
  the node's metrics endpoint".
- **Over time:** the gauges stored on the history rows, as stacked columns per node, all on one
  y scale so the nodes compare at a glance. A column without gauges is outlined, not drawn as
  zero.

### Churn

Per node, an inbound row and an outbound row of columns: the peers that joined stand above
zero, those that left below it. The node's heading adds its connected peers in and out, from
its latest list, in either set. The caption says why the counts are lower bounds ([What
`getpeerinfo` lists](#what-getpeerinfo-lists)), and a Zakura node with P2P v2 connections says
how many, since those not upgraded from a legacy handshake are not listed. A column after a gap
in the history, or after a counter fell, is outlined.

Both cards say "Collecting: one point a minute." for a node with fewer than 2 columns. They name
a column by its time (`21:13`), and under All by its day and time (`23 Oct, 21:13`), since All's
columns can cover several days.

### Overlap

With two or more nodes chosen, an UpSet table. Each chosen node has a column, headed by its
name, the IPs in its set and the set's source: connected, the full book with the state picked,
the gossiped set, waiting, or no book. Each membership pattern has a row: ● for the nodes whose
sets hold its IPs and ○ for the others, then a bar of its IPs as a share of the largest
row's, and the IPs. The 15 largest patterns get a row each, largest first, and "other patterns (n)" holds the
rest, so the rows add up to the union of the sets. A chip change narrows the report's patterns
to the chosen nodes, which gives the rows a fresh report on those nodes would give. With one
node chosen the card says "Pick a second node on Mainnet to compare" (or Testnet). No row lists
an IP.

The captions follow the set. For connected peers: Zebra and Zakura peers keep one connection
per IP, so the address books show more ([One connection per IP](#comparing-nodes)). For a book:
what live, stale and failed mean, and, when such a node is chosen, that a node without
`getnodeaddresses` has no book to compare, and that a gossiped set has no states and no inbound
entries, so it takes part under All only.

### Diversity

A concentration table with a row for each chosen node that has a set (a gossiped set under All
only, since it has no states): its entries, the IPv4 and IPv6 shares, the share on the
network's own port among the entries that are not inbound, the inbound share (≥ for a book,
whose inbound counts are lower bounds; a dash for a gossiped set, which does not tell), its
distinct groups, the largest group's entries and share, and the 3 largest groups' share. When
no chosen node has a set there, the card says "No chosen node has a set to show here: see the
notes above."

Then, per node, under its name, what Zeal left out of its list when it left anything out: the
entries it dropped (`dropped N`: an unusable address, or a book's IP whose agent found no room)
and "listed more than Zeal keeps". Then a bar for each of its 10 largest groups and one for
the rest, each a share of its entries, labelled by prefix (a view without prefixes names them
by rank), and two 100 % bars of its IPs with a user agent: by implementation (Zebra, Zakura,
zcashd, other) and by agent (the 5 most common, then other, each shown to its first 64
characters). Both count each IP once. For a book every figure counts the entries in the state
picked. The Table button shows the bars as tables.

## What Zeal keeps

Peer addresses and user agents stay in PeerWatch's memory, the latest list per node, until
the run ends or the node is removed. A book stays there too, on the desktop only, the latest
per node, until the run ends, the node is removed, or 10 minutes pass without a book view
asking for it (`BOOK_KEEP`); it never enters PeerWatch's samples, the Recorder or the website. They are never written to disk or to the logs: errors are
logged by their kind only, the code that reads an answer runs where a panic's message is never
logged, and the types that hold an address print none in their `Debug` output. What PeerWatch
publishes to the rest of Zeal is counts only; a report adds the group prefixes and the agents
above for the desktop, and no IP.

The counts are stored. Each node's history row carries the peers that joined and left it, as
lifetime counters, and its address book by state from its metrics page. The 10 s rows leave
them out; the minute rows that carry them are kept 31 days and the 10-minute rows 2 years
([History on disk](RESOURCES.md#history-on-disk)). `get_peer_history` reads them back for a
network's Running nodes. No address or agent is stored.

Answers are checked before they are kept. An address must parse as `ip:port` or
`[ip]:port`; an IPv4-mapped IPv6 address becomes the IPv4 one, and an unspecified address or
port 0 is left out and counted. A user agent is mapped to printable ASCII, anything else
becoming `?` (so bidi overrides and zero-width characters cannot disguise it), then cut to
256 bytes. How many entries were left out, whether the node listed more than the 1,000 peers
kept, and the last poll's failure are kept with the counts. A connection state other than zebrad's (`connected`, `never_connected`, `failed`,
`connecting`, or `responded` and `attempt_pending`) reads `other`.

A book is checked the same way, up to 5,000 entries. Its agents are mapped to printable ASCII
first, and each IP keeps one, from its entry with the newest `last_response`. A book keeps at
most 256 distinct agents: an IP whose agent finds no room is counted as dropped, but its
entries keep the implementation read from it.
