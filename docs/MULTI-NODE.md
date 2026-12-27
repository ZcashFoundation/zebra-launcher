# Running several nodes

> Zeal runs up to eight nodes: zebrad, and Zakura, the one other kind (below), from a
> zakurad the user picks. [ARCHITECTURE.md](ARCHITECTURE.md#nodes) describes what is built;
> where the two differ, it describes the code.

Zeal runs several bundled `zebrad` nodes on Stable, Beta or Nightly. The maintainer asked
for "great UX and support for running multiple node implementations at once". Zeal runs two:
zebrad (Mainnet and Testnet, or different pinned channels) and Zakura. This document
proposes how.

Decided 2026-12-08: Zeal does not run zcashd's compatibility build, Zebend, Zaino, Zallet or
any other program through a generic adapter. Two implementations cover the goal, comparing
nodes, and a generic adapter would need configuration, readiness and exit rules nobody asked
for. A Zebra fork runs as a zebrad node from a picked file, and a Zakura build as a Zakura
node. A `launcher.json` that names another kind does not load: it is moved to
`launcher.json.corrupt`, as any file that does not parse is.

## Goals

- Run several Zcash nodes side by side from one window, each with its own data folder,
  ports, configuration, logs and restart policy.
- Keep the single-node case as simple as it is now. Someone who wants one Zebra node goes
  through the same first run and sees one node.
- Make the dangerous combinations impossible or obvious before they happen: two nodes on
  one port, two nodes on one data folder, more chain data than the disk holds.
- Keep the project's rules: Rust only, a thin Tauri layer over testable crates, no mutexes.

## Non-goals, for now

- Nodes on other machines. Every node is a child process of Zeal on this computer.
- Containers. Docker images exist for some kinds; a container runtime would be a later
  "where it runs" option, not a node kind.
- Building binaries, or downloading any but Zebra's and Zakura's verified Linux releases
  ([Releases](#releases)). Otherwise a node runs the bundled zebrad or a binary the user has.
- Being a wallet or an indexer: Zeal runs full nodes only.

## Concepts

### Node

A node is one supervised process and everything Zeal keeps for it:

| Field | Meaning |
| --- | --- |
| `id` | A short, stable slug (`zebrad-mainnet`, `zakura-mainnet-2`), unique, used in paths, commands and events. Not given to a new node while `<app data>/nodes/<id>` exists, so a removed node's kept folder holds its id back. |
| `name` | What the UI shows ("Zebra · Mainnet"), editable. |
| `kind` | The implementation: `zebrad` or `zakura`. Decides the adapter (below). |
| `network` | `Mainnet`, `Testnet` or, later, `Regtest`. |
| `program` | Where the binary comes from, resolved to a file at every start: `Bundled` (Stable zebrad, retaining the old `{"from":"bundled"}` wire shape), `BundledBeta` (`bundled_beta`) or `BundledNightly` (`bundled_nightly`), mapped by `NodeProgram::channel()` / `from_channel()`; `Release { tag }` (a release Zeal downloads and verifies, on Linux only: [Releases](#releases)) or `File { path }` (a binary the user picked, unverified, checked before a node takes it: [Picked programs](#picked-programs)). Bundled programs are zebrad's. A node can move to another available bundled channel or a picked file from its next spawn, and to a release from its next start; a configuration save that restarts it counts as one, so the release is downloaded before the file is written. A restart into a program that cannot be had (a release that does not download or verify) fails before it stops the node, which keeps running the program it has, and says so: "the node's program is not ready, so nothing was stopped: <why>" (a save's: "... so nothing was saved: <why>"), not "could not start". |
| `data_dir` | The node's chain state. Defaults to `<app data>/nodes/<id>`; a node may use a folder of its own, but no two nodes may share one. |
| `ports` | The ports the node listens on (P2P, RPC, metrics, health), assigned when the node is added and kept until the user changes them (see [Ports](#ports)). |
| `autostart`, `stop_grace_secs` | Today's global settings, per node. |

### Kind adapter

What differs between implementations is data, not a trait: one `Impl` per kind in
`launcher-core/src/impls.rs`, which a node's kind picks (`impls::of`), so the supervisor,
the registry and the UI stay generic:

| | zebrad | Zakura |
| --- | --- | --- |
| Command | `zebrad -c <node>/zebrad.toml start` | `zakurad -c <node>/zakura.toml start`; `-c` is always passed, or Zakura reads `~/.config/zebrad.toml` |
| Environment | `ZEBRA_*`, `ZAKURA_*` and `ZEAL_*` removed, in any case; `ZEBRA_TRACING__USE_COLOR` and `…FORCE_USE_COLOR` false | the same removed (Zakura reads both prefixes and fails on a key it does not know); `ZAKURA_TRACING__USE_COLOR` and `…FORCE_USE_COLOR` false |
| Ports | P2P, RPC, metrics and health: 8233/8232/9999/8080 on Mainnet, 18233/18232/9999/18080 on Testnet | the same, plus QUIC on UDP: 8234, 18234 on Testnet |
| Managed keys | those in [ARCHITECTURE.md](ARCHITECTURE.md#config-protocol) | the same, plus `network.identity_dir = <node>/identity` (else nodes share one iroh key), `network.zakura.listen_addr = 0.0.0.0:<QUIC port>`, and `state.storage_mode`: `"pruned"` for a pruned node, `"archive"` otherwise |
| Logs | `zebrad::` and `zebra_` targets, "Zebra" in messages | `zakurad::` and `zakura_` targets, read as zebrad's for analysis (`canonical_target`) and shown as written; "Zakura" and "zakura" in its configuration and fatal errors |
| Exit classes | [ARCHITECTURE.md](ARCHITECTURE.md#supervisor) | the same, from Zakura's own lines: a database it cannot open and a QUIC port in use end with a WARN `shutting down Zakura due to an error` line and exit 1; its panics unwind (exit 101), and one it catches and outlives by 10 s is not how its run ends. Its database error does not say whether a lock, the folder's permissions or a broken database is to blame, so it is `DbOpenFailed`, not `DbLocked` |
| Metrics | as read | `zakura_state_rocksdb_*` read as `zebra_state_rocksdb_*`; `zakura_state_static_files_total_disk_size_bytes` (from 1.9.1 its finalized transactions, most of the chain, are in static files outside RocksDB) added to the database's disk size; `zakura_quic_bytes_{received,sent}` (with or without `_total`) added to the network in and out totals |
| Pruning | not offered | chosen when the node is added, for good; keeps Zakura's minimum of 10,000 blocks of transactions |
| Settings → Advanced (the config editor) | the form and the file as text | the file as text only, its changes counted by its text: the form's schema is zebrad's |

A `launcher.json` whose Zakura node runs a bundled program breaks the list's rules and is
moved to `launcher.json.corrupt`. A port it gives twice, in one node or two, is dropped from
the later one, which gets a free port when Zeal opens; so is a second port of one role, or a
port of a role the node's kind does not listen on (QUIC on a zebrad). A save that gives a
port or a role twice, or such a role, is refused.

## The kinds

What each kind needs from Zeal, from its project's releases, documentation and source as of
2026-11-02. Facts marked "unconfirmed" are to be checked before the phase that adds the kind.

| Kind | Runs on | Binaries | Uses | NU7 (Mainnet 3,543,405) | NU8 (Mainnet 3,685,000) |
| --- | --- | --- | --- | --- | --- |
| zebrad | Linux, macOS, Windows | bundled with Zeal | — | 8.0.0 follows it | 8.0.0 follows it; 7.x does not |
| Zakura | Linux x86-64 and arm64 | signed release tarballs | — | from 1.7.0 | unconfirmed |

Only zebrad runs everywhere. The add-node dialog therefore shows each kind's platforms and
explains why a kind cannot run on this computer instead of hiding it.

### zebrad

The Zcash Foundation's node is bundled in three pinned channels: **Stable**
(the existing `ZEBRAD_VERSION`/`ZEBRAD_COMMIT` release, 8.0.0 at this pin),
**Beta** (7.1.0-alpha.0 at commit `9889683`, dated 2026-10-30), and **Nightly**
(7.1.0-alpha.0 at commit `7ae1a82`, dated 2026-11-02). Stable is the default and
recommended choice. Beta and Nightly are each offered only when their semantic
version is newer than stable's; otherwise they share one line, "Beta/Nightly: none
newer than Stable", a non-fatal state that leaves Stable selectable, and a node
already on one keeps running it. Each channel is one radio line: its name, version and
a short tag (recommended, preview, development build), with the short commit and pin
date in its tooltip. At these pins
both are older than Stable, so neither is offered: they halt on Mainnet after
block 3,684,728 (about 17 Dec 2026 01:30 UTC), do not follow NU8, and have been
off Testnet since block 4,726,000. See
[SIDECARS.md](SIDECARS.md) for the full pins and build provenance.

Every zebrad node uses its selected channel's binary with its own config, data
folder and ports. The channel is picked as the node is added and can be switched
in the node's Settings, where the database format matters: there the database
warning shows once, under the channels, when the pick changes the node's channel. Stable 8.0.0 moves a node's `state/v29` database to
`state/v30`, which the older Beta and Nightly pins do not read: a node on
either can be switched to Stable, but not back. In general, a newer Zebra can
upgrade the database to a format that an older one cannot reopen.
`update_node` accepts a move to another available bundled channel, which the
node's next start runs. A development build from an arbitrary Zebra git ref is
a `File` program.
zebrad halts a number of days after its release that each release sets (56 for 7.0.0, 7
for 7.3.0, 32 for 8.0.0), so every node's end of support is shown on its card.

### Zakura

A Zcash full node forked from Zebra by Valar Group and Project Tachyon
([zakura-core/zakura](https://github.com/zakura-core/zakura)), built for scale.

- Releases (1.8.0, 2026-11-02) ship Linux x86-64 and arm64 tarballs with a `SHA256SUMS`
  signed with minisign; nothing for macOS or Windows. Default x86-64 builds need the BMI2
  and ADX CPU extensions.
- `zakurad -c <file> start`, with `zakura.toml` in a schema that mirrors zebrad's: the keys
  Zeal manages for zebrad all exist, and sections reject unknown keys as zebrad's do. A
  `zakura` adapter derives from the zebrad one with its own binary, file name and keys.
- It reads `ZAKURA_*` and, deprecated, `ZEBRA_*` variables: Zeal removes both from its
  environment, as it removes `ZEBRA_*` for zebrad.
- RPC and metrics are off until configured; cookie auth is on by default. P2P is 8233 or
  18233, plus a QUIC listener on 8234 (UDP) that is on by default off Mainnet: Zeal gives
  every Zakura node a QUIC port and sets it on every network.
- Pruning: `[state] storage_mode = "pruned"` (keeping at least 10,000 blocks of
  transactions), one way only. Pruned snapshots (about 12 GiB) and archive ones (256 GiB) are
  published with a `latest.json` and SHA-256 sums but no signature: Zeal can offer "start
  from a snapshot", saying it is checked against the published checksum only.
- Its database formats are its own: `v30` in 1.8 and `v32` in 1.9.1, where zebrad's are `v26`
  (1.9 to 2.3), `v27` (2.4 to 5), `v28` (6), `v29` (7) and `v30` (8, the same number as Zakura
  1.8's). It reuses an older database in its state folder, a zebrad one included: it renames
  the newest one older than its own format, down to `v26`, into it and upgrades it, and zebrad
  cannot read it again. Like zebrad it halts at its end of support (1.8.0 at height
  3,643,309, early December 2026).

### What this means for the design

- **Platforms.** Zakura is Linux only; the dialog says so.
- **Several nodes, one address.** Zebra accepts one connection per IP address by default
  (`max_connections_per_ip`), so two nodes on the same network behind one address compete for
  the same peers: each remote peer takes only one of them. Zeal warns when a second node of a
  network is added, and suggests it only where it is wanted (a Testnet node, a node under
  test).
- **Ends of support.** zebrad and Zakura halt at a known height; Zeal shows each node's and,
  for programs the user provides, links to the project's releases. On Linux, Zeal downloads
  and verifies Zebra's and Zakura's releases itself ([Releases](#releases)).
- **Authentication.** zebrad and Zakura both use a cookie.

## Backend

### Registry

A `NodeRegistry` actor in `launcher-core` owns the node list (persisted in `launcher.json`)
and one `NodeRuntime` per node: today's supervisor actor, RPC monitor, metrics poller and
config handle, created from the node's spec and its kind adapter. Commands are routed by
node id over channels; the registry publishes a `watch<Vec<NodeSummary>>` (id, name, kind,
network, phase, height, tip, peers, last block, disk) for the overview and the tray. No
locks: each node's actors own their state, as the single node's do now.

The supervisor changes little. It already takes its command line as configuration
(`SupervisorConfig { command: ZebradCommand, .. }`); that becomes a `LaunchSpec` (program,
arguments, environment, working directory, stop method) plus the kind's exit classifier,
so each kind's messages map to the classes (`ConfigError`, `DbLocked`, `PortInUse`,
`EosHalt`). Each node keeps its own log ring, log file,
pidfile and restart policy under `<app data>/nodes/<id>/`.

### Revive after a give-up

The supervisor restarts a crashed node after 1 s, doubling to 60 s, and gives up after 5
crashes in 10 min; it gives up at once on a port or a database another program holds, or a
program that cannot be started. On the desktop the node then waits for the user. In headless
(decision D2, `Headless::revive`, `SupervisorConfig::revive`) it is revived: a start is
scheduled an hour after the give-up, then 2 h, 4 h and so on up to 24 h after each further one
(`policy::RevivePolicy`, which reuses `RestartTracker`'s doubling). The wait counts the time
the computer sleeps: a revive due during a sleep comes within a minute of the wake.

- Every class but a configuration error, an end-of-support halt and a clean exit is revived
  (`policy::revivable`), Zakura's `DbOpenFailed` included, since Zakura reports a database
  another program holds that way. A node the user stopped is never revived.
- A user's Stop cancels the revive and leaves the node Stopped; a user's Start replaces it and
  starts the count over. A run that is Running for an hour starts the count over too.
- The revive starts through the node, as a user's Start does: when it comes due, the
  supervisor announces it (`SupervisorHandle::revives_due`), and the node takes a start permit,
  resolves its program again (a release downloaded and verified first) and hands the start
  back (`SupervisorHandle::revive`). So a release that could not be downloaded at the give-up
  (GitHub down, the network not up yet) runs once it can be. A node that cannot take the permit
  (a data change or a config apply under way) waits for the next revive.
- The phase stays `Failed` until the revive spawns; `Status.revive_at` says when it comes, and
  stays set while the node prepares it. The status strip shows it, offers Stop, and the GAVE UP
  alert names it ([ALERTS.md](ALERTS.md)). A data change waits for the node to be stopped, as it
  does while the node runs.
- Each revive counts in `Status.restarts`, and the run it spawns is a run of its own in
  `runs.jsonl`, so the comparisons show it. A revive that cannot start anything fails at once
  and doubles the wait as a failed run does, and so does one that finds a zebrad an earlier
  Zeal left running on the node.

### Picked programs

A node of either kind may run a file the user picked (`NodeProgram::File`). Picked files are
**unverified**: Zeal checks only that the file is the kind's program, not who built it or
what else it does, and runs it with the user's rights. Before a node takes one, at add and
at update, `impls::check_program(kind, path)` runs it on a blocking task, off the registry
actor, and refuses it with a sentence unless:

- the path is a full path to a regular file that may be executed (its Unix mode);
- its first bytes make it a program for this computer: ELF on Linux, Mach-O on macOS, PE on
  Windows ("this is a Linux binary", "this is a script, not a binary");
- `--version` answers within 5 s, in the environment the kind's nodes get (`ZEBRA_*`,
  `ZAKURA_*` and `ZEAL_*` removed), its output read up to 64 KiB;
- the answer's first word is the kind's program ("this is zebrad, not zakurad").

A `--version` that fails is refused with what the program wrote to stderr: a Zakura x86-64
build on a CPU without BMI2 or ADX says so itself. A Zakura node runs a picked file or a
verified release; a node whose program changes to a picked file gets it at its next spawn,
a crash restart too. The path is checked once, as it is picked: a file replaced there later runs
unchecked. The add-node dialog picks the file with the system's file picker (`pick_program`) and
shows the check's answer (`check_program`) before a node takes it.

### Releases

Zeal downloads and verifies Zebra's and Zakura's releases itself, on Linux only: neither
project publishes binaries for another system. On macOS and Windows a node cannot take a
release ("Zebra and Zakura publish Linux binaries only"); bundled channels and picked files
still work. One task, `releases` in `launcher-core`, owns `<app data>/programs` and
`<app data>/zeal/releases.json`, and downloads one release at a time, in the order asked.

- **Nodes.** A node takes a release by its tag, one of the window or any typed tag that can
  name a folder; nothing is downloaded then. Its start downloads and verifies the release
  first, unless Zeal keeps it unchanged (a kept release whose program changed or went is
  downloaded again); meanwhile its status names the release (`Status::downloading`), the
  strip reads "Stopped · downloading v1.9.1…" and offers Stop alone, which ends the start.
  The Dashboard's verdict reads "Starting", "Downloading and verifying v1.9.1 before
  zakurad starts", with nothing to press; the overview's card reads "Downloading v1.9.1",
  the sidebar "downloading", and the status dots of the sidebar, the card and the node's
  header turn busy; the tray counts the node as starting, so its Stop ends the start.
  A restart of a running node, the strip's or a configuration save's, downloads the release
  before it stops the node, and its status names the release the same way: the strip reads
  "Running · downloading v1.9.2…", and the node shows as running everywhere else. A stop
  meanwhile ends the restart and the line with it; a configuration save's ends too when the
  node exits or fails, and the save then keeps the file for the next start.
  Every spawn of it, a crash restart or the config editor's
  restart too, checks the program's size and sha256 against `verified.json` first (about
  100 ms for 50 MB). A release that is not downloaded fails the start as `SpawnFailed`,
  "release not downloaded: <why>", one that failed verification as "release failed
  verification: <why>", and a program changed on disk since its verification as
  "<tag> does not match its verification"; nothing was spawned, so the run shows as never
  ran. When Zeal opens, every release a node uses is fetched in the
  background. A node that halts at its end of support (zebrad does so on Mainnet only) retires its
  release and every older one for good, as `releases.json` records: they stay in the window,
  marked retired, but are not picked for a new node, kept downloaded unused, or followed on
  Mainnet, and no older release takes their place.

- **List.** Every 6 hours and on demand, Zeal asks GitHub for each kind's 100 newest releases
  (`api.github.com/repos/<repo>/releases`), sending the stored ETag back, so an unchanged
  list is a 304 that does not count against GitHub's 60 requests an hour. The answer is read
  up to 16 MiB, and the last good list is kept in `releases.json`. A list that cannot be
  fetched (GitHub refusing it, as its rate limit does, or no network yet) keeps the last good
  one, and the lists are fetched again after 5 minutes, then 30 minutes, then every 2 hours
  until they are. Releases come from this list, never from git tags. The time the computer
  sleeps counts, here and for the retries below: one is due when either the monotonic clock
  (which stops during a suspend on Linux) or the wall clock says so, and Zeal reads the wall
  clock at least once a minute, so a list or a retry that came due during a sleep is fetched
  within a minute of waking.
- **Window.** What Zeal offers of each kind: the 2 newest by version among the `vX.Y.Z` tags
  that are not drafts or prereleases and were published in the last 120 days
  (`releases::window`). A tag outside it, such as a Zebra beta, can still be
  fetched, and runs if it verifies.
- **Download.** The signed checksums come first and are verified
  ([SECURITY.md](SECURITY.md#releases-zeal-downloads)). Then the archive for this computer's
  architecture streams into `programs/.tmp-<random>/`, hashed as it comes, up to 200 MB; its
  sha256 must be the signed one. A download fails once nothing has arrived for 60 s
  (`DOWNLOAD_STALL`), however long it has gone on: a slow link that keeps sending finishes,
  and a failed one starts again from the first byte. Only the
  program is extracted, and it must answer `--version` with the tag's version, alone or
  followed by a `-` or `+` suffix, so 1.9.10 is not taken for v1.9.1 (one that does not run
  on this computer is Unsupported; one too slow to answer, or that the system cannot run for
  the moment (the file still open for writing, no free process slot), Failed). Zeal writes
  `verified.json` beside it, syncs both and the folder to disk, and renames the folder to
  `programs/<kind>/<tag>/`, so a power cut leaves a whole release or a temporary folder. A
  failure removes the temporary folder, and Zeal removes any a crash left when it starts.
- **States.** Each release is Listed, Downloading (bytes done, of the total when known),
  Verified, Failed (tried again after 5 minutes, then 30 minutes, then every 2 hours while a
  node uses it or it is in the window, and at once when asked again; a failed fetch of any
  other release is forgotten at the next cleanup), Rejected (it failed verification: never
  run, nor downloaded again by this version of Zeal, as `releases.json` keeps it; a newer
  Zeal, which may know a newer Sigstore root, tries once more) or Unsupported (no build for
  this architecture, a Zakura x86-64 build on a CPU without BMI2 and ADX, a listed release
  without its signed checksums, a tag GitHub has no such file for, or a program that does not
  run here, in its own words: a newer C library than this computer's, say).
- **Cleanup.** After each refresh of the lists, each retirement, and each change of what the
  nodes use (a node removed, or a run of an older release ended), a kept release that no node
  uses and that is outside its kind's window, or retired, is deleted. A release a node uses, or a run of
  it, is never deleted. Only a folder named as a tag with a readable `verified.json` counts
  as a kept release, so a node's data folder chosen in `programs/<kind>/` stays. A release
  folder that holds anything besides its program and `verified.json` (a node's data folder
  chosen as it, or inside it) loses only those two files, at cleanup and when the release is
  downloaded again, so the chain beside them stays.
- **Commands.** `list_releases(kind)` gives a kind's window and every release with a state,
  newest first; `fetch_release(kind, tag)` downloads one ahead of a start;
  `refresh_releases` fetches the lists now, and fails with each kind whose list was not
  fetched and why, which the program picker shows under its "Look now" until it lists the
  kind's releases.

```text
<app data>/programs/zebrad/v7.3.0/{zebrad, verified.json}
<app data>/programs/zakura/v1.9.1/{zakurad, verified.json}
<app data>/programs/.tmp-<random>/       a download in progress
<app data>/zeal/releases.json            each kind's last list and its ETag, retired and rejected releases
```

`verified.json` holds the program's sha256 and size, the archive's sha256, the commit the
release was built from (Zebra's Sigstore certificate names it), the sha256 of the signature,
and when Zeal verified it.

### Ports

Every Zcash node defaults to 8233 (P2P) and 8232 (RPC) on Mainnet, so two of them collide
unless Zeal assigns ports. When a node is added, Zeal takes the kind's defaults if no other
node claims them and they can be bound, otherwise it moves each one up by 10,000 until it is
free, skipping the other network's defaults: a second Mainnet node gets 28233 and 28232, as
18233 and 18232 are Testnet's, so a tool pointed at Testnet's default RPC port never reaches
a Mainnet node. 8233 and 18233 stay for each network's primary listener: a port moving out of
the way never lands on them, whatever its role, and a P2P port never lands on a port
zebra-network refuses to dial ([HERD.md](HERD.md#ports-a-fix-first)). Near the top of the
range a port moves up by one. The result is stored in
the node's spec. The managed config keys or flags carry the ports, so zebrad's managed
`rpc.listen_addr` becomes "this node's RPC port" instead of a constant. Ports are checked
again at every start; a port taken by something outside Zeal fails the start as
`PortInUse` with the owner named where the OS tells. Each node's Settings list its ports.

Every node also has a health port, 8080 (18080 on Testnet), probed on loopback like the RPC
and metrics ports: zebrad serves `/healthy` and `/ready` there (`health.listen_addr`, with
`health.enforce_on_test_networks = true` so that a Testnet node's `/ready` says whether it is
synced too), and Zeal reads `/ready` once a minute while the node runs
([ARCHITECTURE.md](ARCHITECTURE.md#status-and-metrics)). A node saved before Zeal gave nodes
a health port gets a free one when Zeal opens, out of every other node's way and probed like
a new node's, and the list is saved once with it.

**Probing.** A port is in use when binding it fails as the node's own bind would: with
`AddrInUse`, or with `PermissionDenied`, which is also how Windows refuses a port in an
excluded range (Hyper-V, WSL2, Docker) or one held for exclusive use. On Linux and macOS
`PermissionDenied` means the system keeps the port from Zeal's nodes (one below 1024 for a user
without the rights), and the refusal says so rather than naming another program. Zeal binds
without listening: a P2P port on `0.0.0.0` and on `[::]`, where zebrad listens, so a program
listening for IPv6 only holds it too (a host without IPv6 counts as free there); a QUIC port on
UDP `0.0.0.0`; every other port on TCP loopback. The first node is made with its kind's
defaults: while the first run is not done, Zeal moves it off ports another program holds when
it opens, saving the list once, and probes the ports of the network the first run picks.

**Editing.** `update_node` takes new ports, checked as an add's are: one for each role the
kind listens on and no other role, none 0, no port or role twice, none another node's and
none in use. A port the node
has already is not probed, nor one its running zebrad holds, so a running node's ports can be
edited, and an edit undone before the node restarts. The node takes them at
its next start. Zeal writes them into its `zebrad.toml` at once while it is stopped or failed
and nothing starts it, as for a new network; otherwise its next spawn, a crash restart's
included, writes them and checks and records the ports from the same reading of the node.
The node's Settings tab edits them under Ports, a field per role, and offers "Restart now" while the node runs.

### Data and disk

Each node has its own data folder; adding a node that points at another node's folder is
refused, and zebrad's `DbLocked` class still catches anything outside Zeal. Zakura renames a
zebrad database it finds in its chain state (`state/v26` to `v30`) into its own format, so a
Zakura node is not added on, or moved to, a folder that holds one. zebrad 8 and Zakura 1.8
both write `v30`, so a Zakura 1.8 folder is refused too, the smaller harm. A folder with a
later Zakura database (`v31` and up) is accepted: Zakura upgrades its own. The add-node
flow shows the free space of the chosen folder and an estimate for the kind and network;
when several nodes share a disk, the overview sums their estimates against the free space
and warns before the disk fills, not after.

### Settings and migration

`launcher.json` goes to schema version 3: the global settings stay (updates, appearance,
close to tray, Grafana) and a `nodes` list holds the specs. A version 2 file becomes one
node, `zebrad-<network>`, that keeps today's paths: the same `zebrad.toml`, the same state
folder, the same ports. Nothing moves on upgrade. Removing a node asks whether to keep or
delete its data; deleting uses today's `delete_node_data` rules for that node's folder.

## Commands and events

Every node-scoped command takes a `node` id: `start_node`, `stop_node`, `restart_node`,
`read_config`, `apply_config`, `reset_config`, `get_node_docs`, the snapshot commands and
the log subscription. `get_node_docs` returns `NodeDocs { channel, book, config, changes }`,
with absolute local HTML paths in Tauri and illustrative paths in the browser mock. New
commands manage the list: `list_nodes`, `add_node` (validates a draft spec: ports, folder,
binary), `update_node`, `remove_node`, `pick_program` (the file picker),
`check_program` (runs a picked file with `--version` and checks its kind) and
`suggest_ports`. Events carry the node id (`status { node, status }`,
and so on; a `tick` carries each node's id beside its changed values), and `nodes`
publishes the summaries. The window streams one node's log, the one whose Dashboard or Logs
page it shows: a new subscription, to any node, ends the last, and `unsubscribe_logs` ends it
when no node's page is shown. Each node keeps its own log and analysis while another is
shown, and the backend's warning and error counts badge it meanwhile.

## User interface

### Principles

- **One layout for any number of nodes.** One node, three or none, the window has the same
  sidebar and node header, so adding a second node moves nothing on screen. It opens on the
  overview; with one node that is a short summary, and the node's pages are one click away.
  Add node in the sidebar, and the same item in the tray menu, open the add-node dialog.
- **Every node is recognisable at a glance.** A node keeps a colour and a kind badge
  everywhere it appears: overview, sidebar, tray, log lines in a combined view.
- **Problems are explained before they happen.** Port, folder and disk conflicts show in
  the add-node flow with the fix ("use port 28233 instead"), not as a failed start.

### Layout

A sidebar beside the page, for any number of nodes:

```text
+------------------------+------------------------------------------------------------+
| (zebra) Zeal           |  Zebra · Mainnet  zebrad 8.0.0  [Running] [Stop] [Restart] |
|                        |  Dashboard   Peers   Logs   Docs   Settings                 |
| [Mainnet 3|Testnet 2]  | +--------------------------------------------------------+ |
|                        | |  (today's dashboard, for this node)                    | |
|  Overview          2/3 | |                                                        | |
|  Compare               | |                                                        | |
|  * Zebra          94 % | |                                                        | |
|  * Zakura         97 % | |                                                        | |
|  o Zebra 2     stopped | |                                                        | |
|                        | |                                                        | |
|                        | |                                                        | |
|                        | |                                                        | |
|  + Add node            | |                                                        | |
|                        | |                                                        | |
|  Grafana               | |                                                        | |
|  Zeal settings         | +--------------------------------------------------------+ |
+------------------------+------------------------------------------------------------+
```

- A tab for each network with nodes at the top of the sidebar, with its node count, scopes
  the whole window to one network: the sidebar, the overview, the node pages, and the herd's
  health. A network without nodes has no tab (none at all shows the network shown, whose
  overview says so); Add node offers it. Testnet is marked everywhere in the warning
  tone (a band over the page, the tab, the network chips), so Testnet coins are never
  mistaken for real ones.
  The window shows the backend node's network and moves with it when that changes; the
  add-node dialog starts on the network shown, and a node added on the other network takes
  the window there.
- Under the overview, the Compare page compares the network's nodes, so the sidebar
  offers it only while the network has two or more.
- The sidebar lists the network's nodes with a status dot, the name and one fact (sync percentage,
  "at tip", "stopped", "downloading" while a start downloads its release, or "no answer"
  once a running node's RPC has been quiet for
  30 s, a problem after 5 min, like the dashboard's verdict). The fact gives way first: a
  long name is cut only once the fact is gone. A badge counts the node's warnings and errors
  since its Logs page was looked at. Under 900 px the sidebar folds to a rail of dots.
- A node's page has tabs scoped to it: Dashboard, Peers, Logs, Docs (only for a bundled
  zebrad) and Settings. Settings holds every field of the node, for any number of nodes:
  General (name, start when Zeal opens, stop grace), Program and updates, Network and storage
  (the network while the node is stopped, the data folder with Change… and Open), Ports,
  "Advanced: zebrad.toml" (the config editor, closed by default, under the file's path and, on
  the desktop, Open folder; the ports Zeal assigns are read-only there, "Set by Zeal") and Remove (remove the node, or delete its chain data and keep it). One
  sticky save bar saves the fields and the config draft together. Docs offers
  Book, Config and Changes for that node's channel in a sandboxed, light/dark local
  asset iframe; released pages come from the exact pinned Zebra commit and need no
  network. The status strip becomes the page header, and prerelease version, short commit,
  date and warning stay visible with the node's identity.
- Grafana and Zeal settings (the app-wide ones) stay global, at the foot of the sidebar.
- Ctrl (Cmd on macOS) and a digit follow the sidebar's order: 1 the overview, 2 the
  Compare page, 3 to 7 the node's tabs (Dashboard, Peers, Logs, Docs, Settings). Grafana
  and Zeal settings have no digit.
- The pages' breakpoints follow the page's width, not the window's (CSS container queries
  on the page area), so the sidebar narrows them as it narrows the page: a window of
  1,400 px has a page 1,184 px wide, and the dashboard lays out two cards across, not
  three. Every
  webview Zeal supports has container queries (WebKitGTK 2.38, Safari 16, WebView2); an
  older one would ignore them and keep each page's base layout, which still works.

The tray follows: its tooltip summarises the nodes ("Zeal: 3 running, 1 stopped"), and its
menu has Show, a submenu per node with Start and Stop, Start all, Stop all and Quit. Quit
stops every node, each within its own stop grace.

### Overview

The Overview answers "how are my nodes doing and what do they cost" for the network shown.

```text
  3 running · agree on 2,500,001                                     [Start all] [Stop all]

  ● Zebra · Mainnet 2   Crash loop · 3 crashes in a row
  14:05  [Unreachable]  Zakura · Mainnet  Zeal's Running nodes on Mainnet had no inbound peer in 6h
  > History (3)

  Now
  | Node               | Sync               | Peers | CPU        | Memory  | Chain size | Disk I/O  | Network   |
  | ● Zebra · Mainnet  | 2,500,001 · at tip |    12 | 1.1 cores  | 2.4 GiB | 248.3 GB   | 1.3 MB/s  | 700 kB/s  |
  | ● Zakura · Mainnet | 2,500,001 · at tip |     9 | 3.4 cores  | 4.4 GiB | 12.7 GB    | 80.0 MB/s | 875 kB/s  |
  | Total              |                    |       | 4.6 cores  | 6.9 GiB | 261.0 GB   | 81.3 MB/s | 1.6 MB/s  |
  Total includes Zeal: 0.05 cores · 90 MiB · writes 10.0 kB/s · ...

  Over time   [CPU] Memory Disk I/O Network              Show the last  15 min [1 h] 4 h All
```

- **Header line.** The network's nodes as running (starting included), restarting (in crash
  backoff), failed and stopped (stopping included), each only when there are some, then the
  herd: "agree on" the top block while the nodes agree, its state in a few words while they do
  not, nothing while it checks or without a herd. The network is not repeated: the sidebar
  and the page header name it. A visually hidden live region speaks only when the herd's state
  or level changes, never a second copy of the line. Start all and Stop all sit beside it; Add
  node is in the sidebar, and in the empty state, "No Testnet nodes yet. [Add node]".
- **Problems strip** (`ui/src/pages/overview/problems.rs`). One line per node that is not
  healthy, cause before symptom as the Dashboard's verdict orders them: a crash loop (3
  crashes in a row), a full disk (under 2 GB free), a failure or a silent RPC (the sidebar's
  summary), no peers for 2 minutes, a stalled sync (STALLED open), then a disk running low.
  Each starts with its display name, which opens the node. The herd's sentence follows when it
  asks for attention, with a line per split (sides, tips, hashes, Copy). Then the alerts still
  open ([ALERTS.md](ALERTS.md#on-the-desktop)): time, kind and the node's display name, then
  what the alert says; an alert about a node already listed adds nothing. Without any of
  these the strip reads "All 3 nodes healthy" ("No problems" while one is stopped). Every
  alert about the network or about none sits behind "History (n)", newest first.
- **Now** (`ui/src/pages/overview/table.rs`). A row per node in the list's order: its dot in
  the tone of its problem or of its state, its name (which opens its Dashboard), Sync (height
  and how far, or its state in a word, from the live status, so it never contradicts the
  sidebar), Peers (inbound and outbound in the tooltip), CPU, Memory, Chain size, Disk I/O
  (read plus written a second) and Network (in plus out a second). A node that does not run
  shows only its chain size. The bold Total row adds all the nodes and Zeal; one line under it
  gives Zeal's own figures. Start and Stop are on each node's page. The table fits 1280 px with
  the sidebar.
- **Over time** (`ui/src/pages/overview/overlay.rs`). One chart: CPU, Memory, Disk I/O or
  Network, picked by a segmented switch, each node in its colour and Zeal dashed, in the
  table's units on the axis and at each line's end, over the Dashboard's ranges. Disk I/O and
  Network add two series each (reads and writes, in and out) at each point. A node without
  samples is listed in the legend as "<name> · no history yet". Until two samples exist the
  chart's place is a compact line ("Reading the nodes' history…"), about 80 px high.

The Overview asks for the status document ([ALERTS.md](ALERTS.md#status-document)) at once and
every 30 s while it is shown, one ask for the strip and the table, and `get_series` for the
chart's kinds at once and every 30 s, each time only for the rows after those it holds. Each
node's state, height and peer count follow its tick. The analysis that compares the nodes,
Efficiency and Peers (a sortable table: sync time and cost per block, the cost at the tip,
data per block, restarts; TCP turn-aways, handshakes, ping, per-peer cost and open files,
each cell the figure alone with what it counts in its tooltip) and "Over the same blocks"
(`compare_nodes`, asked only on its Calculate button), is on the Compare page ([PERF.md](PERF.md#the-compare-page)). Each node's
ports and data folder are in its Settings.

Start all starts the nodes side by side, since each start
waits for its node's RPC (up to 30 s); Stop all stops them one after the other.

### Adding a node

A dialog in three steps, each validated as it is filled in:

1. **Kind**: a card per kind with what it is, what it needs (bundled, or a program you
   provide) and where it runs. A kind that cannot run on this computer stays visible, with
   the reason, and cannot be picked.
2. **Details**: the network, the name, the program, the data folder with its free space,
   the ports, and for Zakura pruning.
   - **Data folder.** The new node's own folder, `<app data>/nodes/<id>`, with the id `add_node`
     gives: past the listed nodes' ids and the folders there (`node_ids_with_files`, read each
     time the dialog opens), so a removed node's kept folder is not shown as the new node's.
     Change… picks another folder.
   - **Program.** A bundled channel (Zebra only): Stable by default, or Beta or Nightly
     only when semver-newer than Stable, one radio line each with its version and a short
     tag. A **release** (Linux only; elsewhere the choice is hidden with "Zebra and
     Zakura publish Linux binaries only"): the kind's releases from `list_releases`, each with
     its state (not downloaded yet, downloading with the bytes done, verified with its commit,
     download failed and when it is tried again, failed verification, does not run here), or a
     typed tag. A release that failed verification or does not run here cannot be picked.
     "Download now" fetches it ahead of the start (`fetch_release`); the list is read as the
     step shows and each time the window is shown again, then every 2 s while the dialog is
     open and a download runs. Zakura starts on its newest
     release. A **file**: the system's file picker, then the check's answer, the version or
     why it is refused; a file is unverified, and the dialog says so.
   - **Ports.** One field per role, health and QUIC included, prefilled with the ports
     assigned around the existing nodes', with each move explained ("P2P 18233 instead of
     8233, which Zebra · Mainnet uses"). A port of 0 or one given twice is pointed out at once.
     Untouched ports are left to the backend, which assigns them again and probes them; edited
     ones are sent and checked as an edit's are ([Ports](#ports)).
   - **Prune** (Zakura): keep only the recent blocks' transactions, for good.

   Zakura's caveat, its CPU requirement, shows here too.
3. **Review**: everything Zeal will set up, including the program's label ("v1.9.1 (verified
   release)", "zakurad (unverified, picked by you)") or the channel, then "Add" or "Add and
   start". A release not downloaded yet is downloaded and verified when the node starts; one
   that fails verification while the dialog is open is named here, and Add refuses it.

### First run

The first run opens over an empty window: no page, alert or banner shows until it is done.
Its second step, "What to run", picks the nodes (Zebra, Zakura, or Zebra and Zakura), the
network, and Zebra's data folder. The backend always starts with one bundled Zebra node
(`zebrad-mainnet`, or Testnet once the network is saved):

- **Zebra:** Finish starts it, as before.
- **Zebra and Zakura:** Finish starts Zebra, then opens the add-node dialog on its details
  step for Zakura on the network chosen. Zakura's program, folder and ports are picked there.
- **Zakura:** Finish turns off Zebra's "Start this node when Zeal opens", does not start
  it, and opens the same dialog. Once Zakura is added, the Zebra node is removed, keeping its
  folder (it never ran). If the dialog is cancelled, Zebra stays, stopped, also at the next
  launch. Zakura's suggested ports are the ones chosen while Zebra was listed.

The last step names where the logs are (Zeal settings → Help → Open logs folder).
