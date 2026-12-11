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

## What Zeal keeps

Peer addresses and user agents stay in PeerWatch's memory, the latest list per node, until
the run ends or the node is removed. They are never written to disk or to the logs: errors are
logged by their kind only, the code that reads an answer runs where a panic's message is never
logged, and the types that hold an address print none in their `Debug` output. What PeerWatch
publishes to the rest of Zeal is counts only.

Answers are checked before they are kept. An address must parse as `ip:port` or
`[ip]:port`; an IPv4-mapped IPv6 address becomes the IPv4 one, and an unspecified address or
port 0 is left out and counted. A user agent is mapped to printable ASCII, anything else
becoming `?` (so bidi overrides and zero-width characters cannot disguise it), then cut to
256 bytes. How many entries were left out, whether the node listed more than the 1,000 peers
kept, and the last poll's failure are kept with the counts. A connection state other than zebrad's (`connected`, `never_connected`, `failed`,
`connecting`, or `responded` and `attempt_pending`) reads `other`.
