# Architecture

Zeal is a Tauri 2 desktop app that supervises one or more Zcash nodes (for now up to
eight zebrad nodes, each running one of three bundled `zebrad` channels), streams their
logs, edits their config, shows their status, and provides the selected channel's
documentation offline. A small Rust team must be able to maintain it for years, so the
rules are: Rust only (no Node toolchain), a thin Tauri layer over testable crates, and
no mutexes.

This document describes the launcher as built; where a design doc differs, this file
describes the code.

## Overview

```text
+-------------------------------- Zeal (one process) --------------------------------+
|                                                                                    |
|  ui/  Leptos CSR (wasm) --- invoke / Channel<Vec<LogLine>> ---> src-tauri/         |
|   |   Overview, Performance, Dashboard, Peers, Logs, Docs,           commands,     |
|   |   node Settings, Grafana, Zeal settings                      tray, updater,    |
|   +-- <iframe> Grafana or local Docs assets (sandboxed, no IPC)      exit          |
|                                                                      v             |
|  crates/launcher-core  (no Tauri)                                                  |
|    node registry: the node list, settings actor, one runtime per node:             |
|      supervisor actor  <-- mpsc<Command>     watch<Status> -->                     |
|        | log ring + broadcast<LogLine>       config, RPC monitor, metrics poller   |
|        |                                                                           |
|        v                                                                           |
|      one spawner thread for every node (PDEATHSIG / Job Object)                    |
+--------|---------------------------------------------------------------------------+
         | stdin pipe (closed = stop), stdout/stderr drained
         v
   zebrad (sidecar "zeal-zebrad[-beta|-nightly]"), one process per node;
   the first node's ports:
       RPC      127.0.0.1:8232  <-- cookie-auth JSON-RPC polls: the tip every 10 s, the rest every minute
       metrics  127.0.0.1:9999  <-- Prometheus <-- Grafana 127.0.0.1:3000 (optional)
       P2P      [::]:8233
```

## Crates

| Path | Role |
| --- | --- |
| `crates/launcher-types` | serde types shared by backend and UI (`Status`, `LogLine`, `Settings`, `NodeStats`, `NodeProgram`, `ZebradChannel`, `NodeDocs`, errors), and the stored history's rows and the chart series built from them (`history`: rates with gaps, by-height lines, at most 720 points), and the world map's payloads, which hold 1° cells and countries but never an IP, with the cell of a point and its Equal Earth position (`map`). Builds natively and to wasm; no tokio, no Tauri. |
| `crates/launcher-core` | Logic that does not need Tauri: the node registry and node specs, per-channel sidecar resolution, supervisor actor, process control (unix/windows), log parsing and classifiers, log file, pidfile, restart policy, config, settings, RPC monitor, the ResourceHub and the machine sampler, the history recorder, GeoIP, the crawler and Origins (`geo`, `p2p`, `origins`), the alerts and the status document (`alerts`), the status server (`http`), paths, end-of-support and install kind; the startup sequence that starts them (`zeal`) and the layer that copies the launcher's events into the nodes' logs (`logging`). |
| `crates/launcher-core/src/bin/fake-zebrad.rs` | Scripted stand-in for zebrad, used by tests and PR bundle builds. |
| `crates/zeal-headless` | `zeal-headless`, Zeal without a window for a Linux server: its config file (`headless.toml`, applied to `launcher.json` at each start), `zeal::start` in headless mode, systemd's notify protocol (`sd_notify`), the stop on SIGTERM, and the website, whose UI `build.rs` embeds ([HEADLESS.md](HEADLESS.md#the-website)): `web.rs` routes, `web/auth.rs` the tokens and sessions, `web/guard.rs` the Origin and Host checks, `web/assets.rs` the UI's files, and `web/cmd.rs` the desktop's commands, one table row each with its role, run on `Zeal`'s handles as `src-tauri/src/commands.rs` runs them ([WEB.md](WEB.md#commands)). Linux only. |
| `crates/launcher-herd` | Pure rules for the nodes Zeal runs together: the herd's agreement engine (placement, the fork search, the nodes' and the herd's states, their words, and zebrad's network upgrade heights for the block spacing). Native and wasm, no I/O; the UI's mock runs it too. |
| `src-tauri` | Thin Tauri 2.12 app: commands, the `Channel` bridge, per-channel sidecar and offline documentation resources, tray, updater, exit flow, capabilities. |
| `ui` | Leptos CSR crate built by trunk into `ui/dist`. Talks to Tauri through about 100 lines of hand-written `wasm_bindgen` externs to `window.__TAURI__`. |

Single sources of truth: `[workspace.package] version` in [`Cargo.toml`](../Cargo.toml)
for the launcher version; `ZEBRAD_VERSION`/`ZEBRAD_COMMIT`/`ZEBRAD_DATE` for Stable and
the `ZEBRAD_BETA_*` and `ZEBRAD_NIGHTLY_*` root pins for the other channels; and
[`rust-toolchain.toml`](../rust-toolchain.toml) for the toolchain.

## Actors

Each piece of state has one writer: an actor owns it, and the others read what it publishes
over `watch`, `broadcast` or `mpsc` channels. An actor is a task, or a thread of its own
where its work blocks on the disk. Nothing takes a lock ([No mutexes](DEVELOPMENT.md#no-mutexes)).

| Actor | Runs as | Owns (single writer of) | Publishes | Read by |
| --- | --- | --- | --- | --- |
| Registry, one | a task | the node list and each node's runtime | `watch<Arc<Vec<NodeHandle>>>`, `watch<Vec<NodeSummary>>` | commands, the bridge, the herd, the Recorder, the machine sampler, the Alerts task |
| Settings, one | a task | `launcher.json`: the settings and the node list | `watch<Settings>`, `watch<Vec<NodeSpec>>` | the registry, the updater, the Notifier, commands; the crawler and Origins (`crawl_network`) |
| Supervisor, one per node | a task | the zebrad child, its run and phase, the 2,000-line log ring, the run's log counts | `watch<Status>`, `watch<Option<TreeProbe>>`, `broadcast<LogLine>`, `watch<LogCounts>` | the monitor, the metrics poller, the hub, the herd, the Recorder, the Alerts task, the bridge |
| Log-file writer, one per node | the thread `zebrad-log-writer` | `zebrad.log` and its rotations, through a 64 KiB buffer: at most one write a second | — | — |
| Spawner, one | a task, and the thread `zebrad-spawner`: one more each time a request waits while every thread has spent `SPAWN_STALL` (2 s) on one spawn | every node's spawn; on Linux `PDEATHSIG` follows the thread that spawned it, and each thread lives as long as the registry | — | the supervisors |
| RPC monitor, one per node | a task | the run's `RpcClient` (its cookie and connections) and the tiers' timers; the perf prober while the node is probed | `stats`, `details`, `rpc_error`, `rpc` (the client) and `probe` (`ProbeTip`); every request adds to `NodeHandle.requests` | the herd, PeerWatch, the Recorder, the Alerts task, the bridge's tick |
| Metrics poller, one per node | a task | the `/metrics` reads, every 30 s | `watch<Option<MetricsSnapshot>>` | the Recorder, the Alerts task, the bridge's tick |
| ResourceHub, one | a task; each read on `spawn_blocking` | a fold per node run, and Zeal's own | each node's `resources` and `ended`, Zeal's row (`HubHandle::zeal`); `RecMsg::RunClosed` and `RecMsg::Memory` to the Recorder | the Recorder, the Alerts task, the bridge's tick |
| Machine sampler, one | a task; each read on `spawn_blocking` | the computer's and the data volumes' readings | `watch<Option<MachineResources>>` | the Recorder, the Alerts task, the bridge's tick |
| Herd, one per network | a task, started again by the task beside it after a panic, which counts the restart for ZEAL ERROR | its agreement engine | `watch<HerdView>` | the bridge, `get_herd`, the Alerts task |
| PeerWatch, one | a task, which starts its actor again after a panic and counts the restart for ZEAL ERROR; a placing job at a time on `spawn_blocking` | each Running node's latest `getpeerinfo` list, polled once a minute, and its run's join and departure counts; while a book view asks, each node's address book; with a GeoIP table, a 2-byte place per entry of each ([PEERS.md](PEERS.md#the-map)) | `watch<Arc<BTreeMap<NodeId, PeerSample>>>`, counts only; `watch<Arc<OwnNet>>`, Mainnet's own nodes for the crawler, which print counts only; lists and reports over its command channel | the Recorder and the Alerts task (each tick); `get_node_peers` and `get_peers` ask it |
| Geo, one | a task; the table's build on `spawn_blocking` | the GeoIP table in `geoip/` and its download, only when asked ([MAP.md](MAP.md#geoip)) | `watch<GeoView>`: the job's state and the table, whose lookups take `&self` | PeerWatch, the crawler; `geoip` sends it Fetch or Cancel |
| Crawler, one | a task that follows the Network crawling setting and, while it is on, runs the crawl on the thread `zeal-p2p` (a current-thread runtime, whose one blocking thread `zeal-p2p-dns` resolves the seeders); each change of the setting ends that crawl, so off and on again, however quickly, starts a fresh one, and after a panic it waits for the setting to turn off ([MAP.md](MAP.md#network-crawling)) | in that thread's memory only: the crawl table, the probes and listener connections, the first sightings, and the limits and budgets, all dropped when crawling turns off | `watch<Arc<CrawlView>>`: cells and counts, no IP; each block's first sighting over `mpsc<Heard>` (32), with no IP; `Arc<P2pCounters>`, atomics that outlive the crawl | Origins (the sightings); `get_peers` (the view, on Mainnet's map); the Recorder (the counters' bytes, as Zeal's `ni` and `no`) |
| Origins, one | a task; not started again after a panic | while crawling is on, Mainnet's blocks (≤ 1,000) with their counts, the `getblock` bucket and the blocks due to be asked again, cleared at each change of the setting: off, or off and on again ([MAP.md](MAP.md#block-origins)) | `watch<Arc<OriginsView>>`: places, countries, tags and counts, no IP; `OriginsView::origins` answers from it with no round trip | `get_origins` |
| Recorder, one | the thread `zeal-recorder` | every series' history files, 6 h ring, `node.json` and `runs.jsonl`; the perf records' files ([PERF.md](PERF.md#storage)) | `watch<Arc<Latest>>`; series, peer-history, comparison and perf-record answers | `get_series`, `get_peer_history`, `compare_nodes`, the Alerts task |
| Alerts, one | a task, which starts its actor again from `alerts.json` after a panic; each write on `spawn_blocking` | the alert rules' state (`alerts.json`), `events.jsonl`, the newest 50 alerts ([ALERTS.md](ALERTS.md#the-alerts-task)); the perf probe sets and records ([PERF.md](PERF.md#records)); it asks no node anything | `watch<Arc<StatusDoc>>` every 10 s; each alert on a bounded `mpsc` for the webhook; each network's `watch<PerfPlan>`; each perf record to the Recorder; `watch<Arc<PerfPages>>`, each network's Performance page, built again with its perf figures ([PERF.md](PERF.md#the-performance-page)) | the app's state (`Zeal::status`, `Zeal::perf`), the Notifier, the status server |
| Notifier, one | a task, which starts its actor again from `outbox.json` after a panic and counts the restart for ZEAL ERROR; each write on `spawn_blocking` | `outbox.json`, the webhook's POSTs, the heartbeat's GETs and the digest ([ALERTS.md](ALERTS.md#webhook)) | `watch<NotifierHealth>` | the Alerts task |
| Status server, one when on | an accept task that gives each connection one of 16 slots and closes one past them, a task per connection, and a task that turns each status document into JSON once ([ALERTS.md](ALERTS.md#status-server)) | its listener | `GET /status` and `/healthz` | HTTP clients |
| Website, one when on (`zeal-headless`) | an accept task on `http::serve` that gives each connection one of 64 slots and closes one past them, and logs the refusals' counts once a minute, and a task per connection; a task per command, which keeps its permit until it ends, so a command outlives its client. The accept task ends at SIGTERM or SIGINT, then the writes in flight end, 10 s at most, before the nodes stop ([HEADLESS.md](HEADLESS.md#the-website), [WEB.md](WEB.md)) | its listener; the UI's files, embedded in the binary; the sessions, a `watch` each connection changes with `send_modify`, and the refusals' atomic counts; the commands' permits, a `Semaphore` of 4 reads per role and one of 16 writes, held by each answer's body until hyper has written it | the UI's files and the sessions' cookies | browsers, through a reverse proxy; the tokens from SIGHUP's `watch<Arc<Config>>` |
| Updater, one | a task, with a child task per job | the update checks, downloads and installs | `watch<UpdateInfo>` | the bridge |
| Bridge (`src-tauri/src/bridge.rs`) | a status forwarder per node, one tick task, a herd throttle per network, the shown node's log pump | nothing: it follows `Visibility` (`set_ui_visible`, Zeal's own hides and shows) and the registry's one log subscription | the events `nodes`, `status`, `tick` and `herd`; the log channel | the UI |

The map's actors ([MAP.md](MAP.md)) start from `p2p::start`, the one function a headless
startup can call alike, in this order: Geo; PeerWatch, which places peers with Geo's table; then
the crawler, which reads both, and Origins, which hears the crawler's sightings. The counters are
made once, before them, so turning crawling off and on keeps Zeal's P2P bytes.

```text
settings.watch() ─crawl_network─▶ watch<bool> ─┬─▶ crawler supervisor ─start/stop─▶ thread "zeal-p2p"
                                               └─▶ Origins (cleared when it turns off)
registry ─┬─▶ PeerWatch ─watch<Arc<OwnNet>> (counts-only Debug)─▶ crawler
          └─▶ Origins: getblock on an own node at the tip ─watch<Arc<OriginsView>>─▶ get_origins
Geo ─watch<GeoView> (state, table)─▶ PeerWatch, crawler;  geoip ─GeoCmd─▶ Geo
crawler ─watch<Arc<CrawlView>> (cells and counts, no IP)─▶ get_peers (Mainnet's map.crawl)
crawler ─mpsc<Heard>(32)─▶ Origins;  Arc<P2pCounters> ─▶ the Recorder (Zeal's ni/no), CrawlView
get_peers{map: true} ─▶ PeerWatch's report with its map layer, plus the crawl
```

What this costs Zeal, measured: [Footprint](#footprint).

## Nodes

Zeal runs a list of nodes, each a zebrad with its own files, ports, configuration, log
and restart policy ([MULTI-NODE.md](MULTI-NODE.md) is the design, phases 1 and 2a the
part built so far). The node registry (`crates/launcher-core/src/registry.rs`) is an
actor that owns the list and a runtime per node: the node's supervisor, RPC monitor (and
the RPC client of its run), metrics poller, request counter, gates (the semaphores below,
per node) and log subscription counter, created from the node's spec (`NodeSpec`, `crates/launcher-core/src/nodes.rs`); the node's
files are brought up to date and its actors started in
`crates/launcher-core/src/runtime.rs`.

```text
  RegistryHandle ──Cmd──▶ registry actor ──▶ watch<Arc<Vec<NodeHandle>>>  (lookups by id)
       │                    │   ▲        ──▶ watch<Vec<NodeSummary>>      (the list, phases)
       │                    │   └── phase changes, finished removals
       │                    ▼
       │          settings actor: launcher.json, settings and node list
       ▼
  NodeHandle ──▶ the node's supervisor, RPC monitor and client, metrics poller, requests
                 and gates
```

- **Commands by id.** Callers look a node up by id in the published handles (no round
  trip to the actor) and act on its own actors: start, stop, configure, snapshots, logs.
  The actor only changes the list and saves it: `add`, `update`, `choose_data_dir`,
  `remove`. Long work (a removal that stops the node and deletes its state, the check of
  a data folder the user chose for a new node, the shutdown at quit) runs in a task that
  reports back, so it never holds up the others; a node being added keeps its name, id,
  ports and folder from other changes until its check ends.
- **Summaries.** A small task per node forwards its phase changes, and a start's download
  beginning or ending, and the actor publishes each node's `NodeInfo` with its phase and
  whether a start downloads its release (`NodeSummary::downloading`), which the tray and
  the `nodes` event follow.
- **Files.** The first node, migrated from a single-node launcher or created at the first
  run, keeps the launcher's own locations (`NodeLayout::Launcher`: `zebrad.toml` in the
  config directory, pid file, cookie and state in the data directory, `zebrad.log` in the
  log directory). Every node added later has a folder of its own, `<data>/nodes/<id>`
  (`NodeLayout::Folder`), with its `zebrad.toml` (and its `.bak` and `.pending`), pid file,
  `rpc/` cookie, `zebrad.log` and, unless another data folder is chosen, `state/`.
- **Adding** (`plan_new_node`): at most eight nodes (`MAX_NODES`); zebrad or Zakura,
  running a program of its kind (a bundled zebrad channel, or a picked file that
  `RegistryHandle::add` checks first); a name no other node has; an id no
  other node has and that no removed node's kept folder uses (the backend picks the first
  free one, `zebrad-testnet`, `zebrad-mainnet-2`, when the draft leaves it out); ports no
  other node has and no other program holds (assigned from the kind's defaults with
  `node_ports` around every node's ports and off the other network's defaults, then around
  ports in use, when the draft leaves them out; `assign_ports` never moves a port onto 8233
  or 18233, which stay for each network's primary listener, and never gives a P2P port one
  that zebra-network 7.0.0 refuses to dial: 8232, 18232, 18344, 8033, 18033, 16125 and
  26125); and a data folder that is not another node's, whose state does not overlap
  another node's, that is not in another node's own folder (removing that node with its
  data deletes the folder whole), and that Zeal can write to when the user chose it
  (`check_chosen_dir`, as for `choose_data_dir`; the node's own folder chosen by hand
  counts as its default). A folder the user chose is compared with links resolved too
  (`check_data_dir`), so a path through a symbolic link, junction or substituted
  drive cannot hand another node's chain to a second node; a folder that does not answer
  within `FOLDER_READ_LIMIT` (10 s), such as another node's on a network mount that
  dropped, refuses the choice by name instead of holding the add, or the node's permits
  in `choose_data_dir`, until Zeal restarts. The add-node dialog shows the
  free space where the chain would go, with the low-space warning for Mainnet, and its
  Change… picks another folder. The
  node's folder and minimal `zebrad.toml` are written, and its runtime created, before the
  list is saved; both go again if the runtime cannot be created or the save fails.
  `RegistryHandle::add_spec`, `zeal-headless`'s on SIGHUP, takes a config file's node as a
  start takes the list's: its missing ports are assigned, its folder may hold a chain kept
  when the file dropped it, and nothing deletes that folder.
- **Changing** (`plan_update`): a name, start at launch, stop grace (next launch), or
  network. A new network moves the ports to that network's defaults around the other
  nodes', renames a default name ("Zebra · Testnet"), and rewrites the managed keys at
  once; it is refused while zebrad runs (a running zebrad keeps the network it started
  on) or a configuration change is being applied. Ids are stable, except while the first
  run is not done: then the first node takes its network's id (`zebrad-testnet`), as
  nothing ran or depends on it yet, and the registry publishes it as a new handle.
- **Removing**: refused for the last node, and for the last one not already being
  removed, so two removals at once cannot empty the list; in headless, whose list may be
  empty, the last node goes too (`RegistryConfig::keep_one`). The removal takes all of the
  node's start permits and its config permit (no start or apply can begin), stops it,
  and checks the pid file: the supervisor removes it when its own run ends, so a live
  zebrad there is one an earlier launcher run left, and the removal fails naming its
  program (zakurad for a Zakura node) and pid
  (the user stops it, or starts the node and lets Zeal stop it). With its data, its chain
  state and data roots are first noted in `<app data>/zeal/deleting.json`, until the deletion
  ends, so the next launch also empties the `state.deleting` of a data folder no listed node
  names any more (a launch that finds that folder missing, its disk unplugged, keeps the
  entry for the next one). Then the node leaves the
  list, which is saved, and the Alerts task forgets it, and only then, in a task, its supervisor ends and its chain state
  is deleted with `delete_node_data`'s rules when asked, then its stored history, which the
  history recorder forgets first so it writes none of it back (`RecMsg::Forget`; also when
  the state was renamed to `state.deleting` but the rest of it could not be deleted), then the
  rest of a folder node's own folder (once the supervisor has closed the log file). Until that deletion ends, a new
  node or a new data folder that reaches the removed node's folders is refused
  (`NodeError::DataDirDeleting`). A quit during a long deletion
  so never leaves the node listed with part of its state gone; what cannot be deleted
  stays, named in the error (`NodeError::LeftBehind`; also a chain state whose data folder
  is missing, its disk unplugged), which the UI shows in the error
  banner since the node has gone. A chain state that cannot be deleted stops the removal
  there: a folder node's own folder stays too, unnamed in the error (with the history,
  unless the state was renamed first, as does the first node's history), for the user to
  delete by hand, as the node is off the list. Kept data stays where it is. A removed node's id is held
  back only while `<app data>/nodes/<id>` exists: the first node keeps its files in the
  launcher's own folders, so its id can go to a new node even when its data was kept.
- **A peer cache of its own.** zebrad's default `network.cache_dir = true` shares one peer
  file among every zebrad of the user, so each node's `network.cache_dir` is managed: the
  node's own folder (`NodePaths::data_dir`: the launcher's data directory for the first
  node, `<data>/nodes/<id>` for the others), where zebra-network keeps
  `network/<net>.peers` (`settings::peer_cache::peer_file`). `NodeSpec.peer_cache` says who sets the
  key: Zeal (`own`), or the node's own `zebrad.toml` (`kept`) for a node saved before Zeal
  set it whose file said `false` or named a folder. Loading the node list decides once for
  every node saved without the field (`settings::peer_cache::adopt`): no key or `true` becomes the
  node's own folder, starting from a copy of the shared file in zebrad's default cache
  folder (made once, never over an existing file; the app passes that folder to
  `SettingsStore::open_in`), and the decision is written back. A node with an
  interrupted apply waits for the next launch, since its file is the abandoned one until
  the runtime restores the backup. `reset_config` gives a `kept` node its own folder: the
  new file has no value of the user's, and the spec is saved as `own`.
- **Ports at every start.** The supervisor tries binding each of the node's addresses
  (P2P on `0.0.0.0` and `[::]`, QUIC over UDP, RPC, metrics and health on loopback)
  before it spawns zebrad: one that another program holds fails the start as
  `PortInUse`, naming the port, before zebrad runs; zebrad's own report of a port in use
  stays the backstop. The probe (`supervisor::refusal`, also behind the ports a node is
  given or changed to) binds a socket without listening on it, so Zeal itself never
  listens on a non-loopback address and the firewall prompt stays zebrad's. The addresses
  are read from the node's spec before each spawn, so a network or port change needs no
  new supervisor (a new one would restart the log's sequence numbers, which the UI merges
  by).
- **Launcher lines** go to the node they are about: an event with a `node` field, or
  inside a tracing span that has one (each node command that changes something runs in
  one, blocking work and a removal's task included), goes to that node's log; any other
  is about Zeal (an update check, startup) and stays in the launcher log, out of every
  node's ring and file. The node's long-lived actors (its supervisor, the supervisor's
  log-file writer and the exit waiter of each run, its RPC monitor and metrics poller, and
  the ResourceHub for its tree)
  outlive a rename by the first run, and the app reads a span's `node` once, when the
  span is made. So they do not keep a span made when they start: each builds the node's
  span again from its spec watch when the id changed (`log_span::LogSpan::Node`; the hub
  each time it logs), and a renamed node's lines name its new id.
- **The updater** sees the nodes as one: `herd_phase` folds their phases (halted at the
  end of support when any node is, running while any is active), the end-of-support
  estimate is the earliest of the running Mainnet zebrad nodes' (kept while they are
  stopped, dropped with a halt once no node is on Mainnet), and a stop for an update
  stops every node that runs and remembers which, to start those again. Which nodes ran
  before an update comes from each node's own phase, not the folded one: the fold shows a
  halt when another node halted, so a Testnet node beside a halted Mainnet one is still
  brought back after a failed install and checked after the update; and the fold can lag
  behind a node that just stopped, which is then not started or checked after the update.

## Channels and offline documentation

`ZebradChannel` in `launcher-types` defines `Stable`, `Beta` and `Nightly`,
with `ALL`, string and display labels, the version/commit/date metadata,
`short_commit()`, `sidecar_name()`, `is_available()` and
`version_matches(reported)`. Stable uses the existing root version and commit
pins. Beta uses `ZEBRAD_BETA_VERSION`, `ZEBRAD_BETA_COMMIT` and
`ZEBRAD_BETA_DATE`; Nightly uses `ZEBRAD_NIGHTLY_VERSION`,
`ZEBRAD_NIGHTLY_COMMIT` and `ZEBRAD_NIGHTLY_DATE`. Stable is the default and
recommended channel. `is_available()` is true for Beta or Nightly only when
its pin is semver-newer than stable, which prevents a stale prerelease pin from
being offered as an upgrade. Otherwise the channel remains visible but
unavailable and disabled; this non-fatal state does not prevent Stable
selection, and a node already on the channel keeps running it. Beta and
Nightly expose their version, short commit, pin date and development warning
in the add-node flow and node details.

`NodeProgram::Bundled` retains Stable's existing `{"from":"bundled"}` wire
shape; `BundledBeta` and `BundledNightly` serialize as `bundled_beta` and
`bundled_nightly`, and are zebrad's only (`NodeError::NotBundled`). `Release { tag }`
(`{"from":"release","tag":"v7.3.0"}`, a release Zeal downloads and verifies) is taken on
Linux by any tag that can name a folder, and refused elsewhere
(`NodeError::ProgramNotOffered`, "Zebra and Zakura publish Linux binaries only"). `File {
path }` is a binary the user picked, unverified: `RegistryHandle::add` and `update` run
`impls::check_program` on it first, off the registry actor, and refuse it with its sentence
(`NodeError::ProgramRefused`). The check wants a full path to a regular, executable file
whose first bytes make it a program for this computer (ELF, Mach-O or PE), which answers
`--version` within 5 s, in the environment the kind's nodes get, with the kind's program as
its first word; its output is read up to 64 KiB, and a failed `--version` is refused with
what the program wrote to stderr. A Zakura node takes a picked file or a release.
`channel()` gives the bundled channel, `None`
for the other two, and `from_channel()` maps back; `label(kind)` names the
program for people ("Zebra 8.0.0 (bundled)", "v7.3.0 (verified release)",
"zakurad (unverified, picked by you)"). The choice is persisted in `NodeSpec`;
`update_node` may move a node to another available bundled channel or a picked file, which its next
spawn runs, a crash restart too: the registry gives the supervisor the new program as it is
saved. A release instead waits for the node's next start, which downloads it. Zeal does not check that it reads the database the node has. The updater's
views count only the nodes on a bundled program, which an update replaces:
`watch_herd` (an end-of-support halt) and `eos_stats`.

`RegistryConfig::with_resolver` takes a `Fn(&NodeSpec) -> io::Result<PathBuf>`,
stored in an `Arc`, which resolves a node's program at every start (below);
`RegistryConfig::new(paths, binary)` runs `binary` for every node, for tests.
Tauri installs `registry::resolve_program` with `sidecar::resolve(&paths,
channel)`, selecting `zeal-zebrad`, `zeal-zebrad-beta` or `zeal-zebrad-nightly`
for the host target; a picked file resolves to itself. A release does not go through the
resolver: on Linux `RegistryConfig::releases` (the `releases` task, which `launcher_core::zeal::start`
spawns and `AppState` holds) gives it, and without one (tests, other systems) it fails with
"release not downloaded: Zebra and Zakura publish Linux binaries only".

**Start with a download.** `NodeHandle::start` (and `restart`) resolves the program before the
supervisor's start: for a `Release` it awaits `ReleasesHandle::fetch`, which downloads and
verifies the release unless it is kept and still matches its `verified.json` (checked on a
blocking thread, by the handle and again by the task before it answers; a kept release changed
or gone since is downloaded again), holding the start permit meanwhile. A stop sent meanwhile
ends the start at once and frees its permit, though the supervisor has nothing to stop yet:
every `SupervisorHandle::stop` is counted as it is sent (`stops`), the start watches the
count, and the supervisor refuses a start whose count moved (`StartOptions::stops_seen`). The
download goes on. A failure is sent to the supervisor as the program's reason, so the spawn
fails as `SpawnFailed` with `spawned: false` ("release not downloaded: <why>", or "release
failed verification: <why>" for one `ReleaseError::Rejected`). A restart, and
an update that changes the program, resolve it before anything else and do not send a failure
(`set_program(keep)`): the restart fails with the reason before it stops the node, which runs
on with its program, crash restarts included. A config apply does so too, while the node runs
(`NodeHandle::program_for_restart`). Neither reads as a failed start: the error is
`StartError::ProgramNotReady`, "the node's program is not ready, so nothing was stopped: <why>"
(an apply's: "... so nothing was saved: <why>"). A start, a restart and an apply all name a
release in the node's status while it downloads (`Status::downloading`). Before every spawn of
a release's program, crash restarts and the config editor's restarts included, the supervisor
checks its size and sha256 against `verified.json` on the blocking thread of its spawn step
(`check_release`): a program changed or gone since fails the spawn the same way ("<tag> does
not match its verification"). The registry tells the task which releases are in use (each
node's program, and the program of a run that has not ended) whenever its summaries change, so
a removal deletes an unused release outside the window at once; it fetches every release in use
in the background when it starts, and retires a release whose run halted with `EosHalt`, and every older one
(`ReleasesHandle::retire`, kept in `releases.json`, `releases::is_retired`). All three channels are bundled for offline
use despite the installer-size cost.

The Docs tab's Book, Config and Changes sections call
`get_node_docs(node) -> Result<NodeDocs, String>`. `NodeDocs` carries the
node's channel and the `book`, `config` and `changes` HTML paths. Tauri resolves
absolute paths under
`resources/zebra-docs/<stable|beta|nightly>/` (`book/index.html`, `config.html`
and `changes.html`) and the UI loads the selected path in a sandboxed local
asset iframe without IPC access. The frame follows the app's light/dark theme.
Release resources are generated from the exact channel commits by
`zebrad-docs.yml`, downloaded as the `zebra-docs` artifact only after all three
sidecar jobs succeed, and require no remote network when read. Every book HTML
page, Config and Changes page, and development fallback has a per-document CSP
allowing mdBook's local/inline assets, `self`/`data:` images and local search
fetches, while denying remote origins, frames, objects, media, workers, forms
and base URIs. Development uses small fallback resources; the browser mock
returns illustrative paths and covers all channel, documentation and loading
states.

## Supervisor

Each node has one actor task that owns its zebrad child. Nothing else touches it.

| Channel | Direction | Carries |
| --- | --- | --- |
| `mpsc<Cmd>` | in | `Start{options}`, `Stop`, `Shutdown`, `Subscribe`, `History{since}`, `Note` (a launcher line for the ring, sent with `try_send`), `Ready{run}` (the RPC monitor's: that run's RPC answered) (`crates/launcher-core/src/supervisor.rs`). `SupervisorHandle::restart` is a `Stop` followed by a `Start`; every other `SupervisorHandle::stop` is counted as it is sent (`stops`), and a `Start` with `StartOptions::stops_seen` is cancelled if a stop came since, so a stop while a node's start is prepared or its restart stops it ends that start too; `send_start` sends a `Start` and returns its answer to wait for, so a command sent after it is handled after the start; a `Start` sent while a stop is under way waits for zebrad to exit, and a `Stop` sent after it cancels it (`SupervisorError::Cancelled`), so the last command wins; applying a config is the `apply_config` Tauri command, built on the same handle. |
| `BeforeSpawn` | in | the step run before every spawn (`SupervisorConfig::before_spawn`), given the start's `StartOptions`: a node's runtime writes its managed keys there and returns the addresses zebrad will listen on, from one reading of the node, which the spawn tries; the RPC, metrics and health ones are the run's `Status.rpc_addr`, `metrics_addr` and `health_addr`. The step, the release check, the port check and the spawn run off the actor loop, so a program or data folder on a share that stopped answering holds no command: a `Stop` meanwhile cancels the start, and the zebrad it spawns is stopped at once |
| `watch<Status>` | out | `phase` (`Stopped`, `Starting`, `Running`, `Stopping`, `Backoff{until, crashes}`, `Failed{class}`), `run` (the current or last run's id), `pid`, `started_at`, the run's `rpc_addr`, `metrics_addr` and `health_addr`, set from the addresses the spawn's step gave, `last_exit` (`ExitInfo{code, class, detail, requested}`), `stale`, `restarts` (automatic restarts this launcher session), `last_stop` (`StopReport{requested_at, exited_at, forced}` for the last requested stop), `build` (`BuildId{sha256}` of the binary the run executed, hashed off the actor loop after the spawn: on Linux through `/proc/<pid>/exe`), `program` (the node's program the run was spawned with) and `commit` (a release's commit, from the `verified.json` the spawn checked it against) (`crates/launcher-types/src/lib.rs`) |
| `watch<Option<TreeProbe>>` | out | the current run's process tree for the ResourceHub (`SupervisorHandle::watch_probe`): run id, pid, and the spawn on the wall and monotonic clocks, read once in `install_run` with `Status.started_at`; on Windows also a `Weak` of the run's job, whose only strong reference is the run's `ChildHandle`. `Some` from the spawn until `finalize`, after the exit drain |
| `mpsc<FinalReq>` | out | Linux, with `SupervisorConfig::final_readings` (a `FinalReadings` whose requests the hub takes): once zebrad exits, the exit waiter, which waits in `waitid(WNOWAIT)` on a thread of its own, sends the run id and the I/O the rusage reports while zebrad is held unreaped, and reaps it once the hub acks or 2 s have passed. It tells the actor first (`ChildEvent::ExitSeen`), so a stop whose grace period ends during the hold is not escalated: zebrad stopped in time, nothing is killed and the stop is not forced |
| `broadcast<LogLine>` | out | live log lines, each with a monotonic `seq` |
| `watch<LogCounts>` | out | the current run's WARN and ERROR lines by level and its stderr lines by stream, with the WARN and ERROR lines of every run (`LogCounts{run, warn, error, stderr, problems_total}`, `SupervisorHandle::watch_log_counts`, `NodeHandle.log_counts`), the launcher's notes included: counted in `record` as each line is kept, the run's counts started again from 0 under the new run's id in `install_run` while `problems_total` carries on, and published as they move; the tick carries them at most every 5 s. The UI badges every node from them (**Log analysis** under [Status and metrics](#status-and-metrics)) |
| `oneshot` | reply | each command's answer; `History{since}` returns lines from the 2,000-line `VecDeque` ring (`SupervisorConfig::history_capacity`), for late subscribers; a `Subscribe` replays the whole ring, so the replay is at most 2,000 lines too; `LogSubscription::from_seq` keeps of it the lines a subscriber does not hold yet |

**Readiness.** A run is `Starting` from its spawn until the node's RPC monitor gets its
first answer to `getblockchaininfo` at the node's RPC address and sends `Ready{run}`
(`SupervisorHandle::mark_ready`); then it is `Running`. A `Ready` for any other run, sent
before a restart, is ignored. No log line gates this, so a zebrad with
`[tracing] filter = "warn"`, a coloured log, or another implementation's targets gets there
too: the log events only classify how a run ends. A start is answered once its run is ready,
or after `START_REPLY_WAIT` (30 s, `SupervisorConfig::start_reply_wait`) with `Ok` and the
node still `Starting`, so the start IPC returns and its start permit drops. A `Stop` ends
the starts waiting on its run at once (`SupervisorError::Cancelled`, the last command wins),
and `NodeHandle::start` and `restart` return `Ok` for a start so cancelled. For the first
30 s of a start the monitor counts a refused call or a cookie not written yet as no RPC
problem, since zebrad is not listening yet; after that, `rpc_error` says why it does not
answer.

The actor also writes a rotating `zebrad.log` for post-crash support
(`crates/launcher-core/src/logfile.rs`), on a thread of its own (`zebrad-log-writer`)
through a 64 KiB buffer. When the queue to that thread empties, the buffer goes to disk if
a second has passed since the last such flush, and otherwise once it has, so no line
waits more than about a second. A buffer that fills goes to disk by itself: at most one
write a second per node, plus one for each 64 KiB of output beyond that. A rotation
writes the buffer out first. The queue holds at most 1 MiB of lines (counted in
an `AtomicUsize`), each charged 64 bytes on top of its own for its channel slot and heap
block, so short lines cannot make it hold more memory than that: when the writer falls
behind, a line that would take it past that is dropped, and the next line written is
preceded by `[launcher] N lines dropped`. Before it
answers a `Shutdown`, the actor closes the file
(`LogFileWriter::close`): it waits, at most 2 s, until the writer thread has put the
queued lines on disk and closed it, so Zeal can exit or delete the node's folder. The Tauri side
(`src-tauri/src/bridge.rs`) streams one node's log, the one whose Dashboard or Logs page the
window shows: `subscribe_logs {node}` takes a new turn of the registry's
(`RegistryHandle::new_log_subscription`, one generation counter for the window in a `watch`,
not one per node), which ends the previous subscription, to whichever node, and
`unsubscribe_logs` ends it without another, when no node's page is shown or the window is
hidden. A forwarder ends as soon as it has been replaced (`LogTurn::replaced`), also when its
node logs nothing, and lets go of its feed and its channel; it asks its turn
(`LogTurn::is_current`) before each send too, so nothing goes out after. A node switched away
from so leaves none behind. A reloaded page's forwarder would go on, since a
send to its channel still succeeds while the webview lives, but the new page's first call
replaces it: the UI makes one even when its first page shows no node's log
(`unsubscribe_logs`, `LogStreams` in `ui/src/app.rs`). It sends the retained history
(at most 2,000 lines, the ring), then live lines in batches into a
`tauri::ipc::Channel<Vec<LogLine>>`: a line that finds no batch pending starts one and arms
a one-shot deadline 100 ms away, and the batch goes out at that deadline, or at once at
1,000 lines. With no batch pending no deadline is armed, so a quiet node's log wakes
nothing (`stream::pump_logs`). When the
bridge lags behind the broadcast, the dropped lines are replaced by one synthetic line
with `stream: Launcher`, level `WARN`, no timestamp and the message `N lines dropped`,
which takes the `seq` of the last dropped line. On a marker the UI asks `log_history {node,
since}` for the lines from the first one it stands for, and `LogBuffer::merge` puts those
the ring still keeps in their places, a real line with the marker's `seq` replacing the
marker. What stays missing, together with any `seq` jump before a marker, shows as one
"… N lines dropped" row. The bridge's batching loop and its marker are in
`crates/launcher-core/src/stream.rs`.

## UI and backend IPC

Commands (`src-tauri/src/commands.rs`) return `launcher-types` structs; errors are strings,
except `apply_config`, which rejects with an `ApplyError {kind, message}`. Every command
about one node takes its id as `node`: `start_node`, `start_node_killing_stale`,
`stop_node`, `restart_node`, `read_config`, `apply_config`, `reset_config`, `get_status`,
`subscribe_logs`, `log_history`, `get_node_peers` (the node's latest peer list from
PeerWatch, which asks the node nothing), `choose_data_dir`, `delete_node_data`, and
`open_path` for a node's folders and metrics page; `unsubscribe_logs` ends the window's log subscription, whichever node it
streams. `list_nodes`, `add_node` (a `NodeDraft`),
`update_node` (a `NodeUpdate`) and `remove_node` manage the list. `get_peers {query}` compares
the connected peers of a network's Running nodes, asking no node, or their address books
([PEERS.md](PEERS.md#comparing-nodes)); with `map`, Mainnet's map also carries the crawl while
Network crawling is on. `get_origins {network, since}` answers from Origins' view: the blocks
added after `since`, an earlier answer's `at`, and their counts ([MAP.md](MAP.md#block-origins)).
`geoip {action}` sends the GeoIP task `fetch` or `cancel` ([MAP.md](MAP.md#geoip)).
`get_peer_history {network, range_secs, since}` returns their address books and churn from the
stored history, in at most 60 columns of the answer's `width` (`PeerHistory`; see "Peer
history" in [The Recorder thread](RESOURCES.md#the-recorder-thread)).
The herd adds the `herd` event (one network's `HerdView`, at most once a second per
network, no node id) and its snapshot `get_herd` (both networks' views); see [The
herd](#the-herd). `get_status_doc {alerts}` returns the Alerts task's newest status document,
without its alert list unless `alerts` ([ALERTS.md](ALERTS.md#status-document)).
`get_perf_view {network, since}` returns the network's Performance page (`perf::PerfView`),
with only the chart points whose `seq` is above `since`, or `null` while the network has no
perf record; a new `rev` voids the points a client holds ([PERF.md](PERF.md#the-performance-page)).
`set_ui_visible {visible}` says whether the UI's page is shown (below).
`get_series {nodes, kind, span, since}` returns the chart series of the named nodes, of
Zeal (`zeal`) or of the computer (`machine`) from the stored history
(`history::SeriesReply`: `series`, at most 720 points each, and `at`, the time of the last
tick's rows; see "History" in [Status and metrics](#status-and-metrics)). A chart that
refreshes passes the last answer's `at` as `since` and gets only the points of rows taken
after it, which it adds to its own; a `since` past `at` (the clock stepped back) gets the
whole span, which replaces them, and the answer's `since` is then empty. A node's height,
blocks behind and by-height series hold only the rows taken since its network last changed
(`node.json`'s `network`), and none while its spec names another network than the one
noted there (a stopped node moved to another network, until its first row with a height on
it); a `since` from before that change also gets the whole span,
with the answer's `since` empty. For a span read
from a coarser tier the Dashboard asks from the start of the step that held `at`, whose
row stood for the step while it was open, and replaces its points from there. The mock
answers from rows it keeps of its own samples.
`get_series` asks for each name once and for the first 10 at most (every node, `zeal` and
`machine`). `compare_nodes {nodes}` compares the named nodes of the first one's network (a node of
another is left out) over the block range they all synced on their chain now (`history::CompareReply`): each node's CPU-seconds, bytes written
and received, wall and running seconds, and the load beside it (the cores Zeal and the other
nodes used, and the rest of the computer's), between its first stored rows at or above the
range's two ends; no figures over fewer than 10,000 blocks. It
reads every stored row of each node's chain, so it is asked only on demand, and the same
names asked again within a minute are answered as they were (see "Common range" in [The
Recorder thread](RESOURCES.md#the-recorder-thread)). The mock answers a made-up range.

Events carry changes the UI did not ask for:

| Event | Payload | When |
|---|---|---|
| `nodes` | the list, a `Vec<NodeInfo>` | whenever a node's info changes |
| `status` | `NodeEvent {node, value: Status}` | every `Status` change of a node, at once: phase changes drive the buttons, and `Status.stale` names a zebrad from an earlier launcher run that blocked a start |
| `tick` | `Tick {at_ms, nodes, machine, zeal}` | every 5 s while the page is shown, with what changed since the previous tick, and none when nothing did; with every value at once each time the page is said to be shown |
| `herd` | one network's `HerdView` | whenever it changes, at most once a second per network; a change while the page is hidden waits, and the latest goes out at once on show |
| `update_info`, `update_state`, `update_health_failed` | `UpdateInfo`, its `UpdateState`, an `UpdateHealthFailure` | every `UpdateInfo` change; its state when that changed; an update that did not come back healthy |
| `window_shown` | a `bool` | Zeal itself hid (`false`) or showed (`true`) its window, which a webview may not report to the page (below) |

A tick (`launcher_core::tick`) carries, for each node whose values changed, a `NodeTick`
with its id and each of `stats` (`Option<NodeStats>`, the RPC polls), `details`
(`Option<NodeDetails>`, the details behind the stats from the same polls), `rpc_error`
(`Option<RpcProblem>`: Zeal's RPC calls to the node are failing; the UI's `NodeState.rpc_error`
has it only from ticks, seeded by the full tick its `set_ui_visible(true)` brings at start),
`metrics`
(`Option<MetricsSnapshot>`: the families in `KEPT_FAMILIES` of zebrad's Prometheus page, read
every 30 s while it runs) and
`resources` (`Option<NodeResources>`: its process tree, read every 5 s from the spawn until
the run is finalized), `ended` (`Option<NodeResources>`: the last sample of its newest run
whose sample was withdrawn) and `logs` (`LogCounts`, never `None`: its run's WARN, ERROR and
stderr lines and the WARN and ERROR lines of all its runs) that changed; then `machine`
(`Option<MachineResources>`: the computer's CPU and memory every 5 s, with the volumes that hold the nodes' data folders,
read every 60 s) and `zeal` (Zeal's own row, which the UI does not show yet). A value left
out is unchanged; on the wire it has no key, while a `None` is `null`. On Linux a run's final
reading is followed within milliseconds by the run's `None`, so a tick usually finds only the
`None` in `resources`: `ended` carries the final reading, and the UI files it in the node's
history before it applies `resources`, skipping one it filed already (a tick with every value
carries it again). The bridge
(`src-tauri/src/bridge.rs`) runs one status forwarder per node, started when the node
appears and stopped when it leaves (by handle serial, so a node that gets a new id during
the first run gets a new one), and one task that builds a tick every 5 s with a
`TickBuilder` over the registry's node list, the computer's sampler and the hub's Zeal row
(`emit_every`). A node new to the builder is carried whole, and a node that left is
dropped. The values a tick carries have no snapshot command: a full tick brings them (below).
The others have one: `get_status {node}`, `get_herd` and `get_update_info`.

A hidden page shows nothing, so the ticks and the herd events wait while it is hidden
(`launcher_core::tick::Visibility`, a `watch<bool>` that is shown at start). The UI sets it
with `set_ui_visible` on each `visibilitychange` and `window_shown` and once at startup, one
call at a time so two cannot arrive out of order. Zeal sets it too when it hides its window (to the tray, or
for the startup error) and shows it (`show_main_window`: the tray's Show, a second launch,
the macOS dock), since a webview may not report that, and tells the UI with the
`window_shown` event: `AppState.shown`, which gates what the UI asks for on a timer, is false
while either the page or Zeal says hidden. While hidden, `tick::emit_every`
builds nothing. Each time the page is said to be shown, even when it already was, a tick
with every current value goes out at once and the 5 s interval starts again from it, so the
UI's call at startup brings every value. `stream::throttle` holds a network's herd change while hidden and sends the latest
at once on show; a show with nothing changed sends nothing. The UI ends its log subscription
while hidden and subscribes again with `since` on show. The UI's 1 Hz clock
(`AppState::now`, `PageClock`) stands still while `AppState.shown` is false: the page hidden
by the webview, or the window hidden by Zeal, which a webview may not tell the page. Shown
again, by either, it waits for the tick the show asks for and moves with it, or after 2 s
without one (the mock, a failed call): moved first, it would read the values from before
the hide as old as the hide was long, and a node that is fine would read "RPC not answering"
until the tick landed. Each second, shown or not, `PageClock::wake_check` also reads the
page's monotonic clock (`performance.now()`) and notices a sleep as the herd's `wake_check`
does: a step 30 s longer by the wall clock than by the monotonic one, which stops in a sleep
on Linux and macOS, or, the page shown throughout, a step of a minute or more by the
monotonic clock, which counts a sleep on Windows (a sleep while hidden goes unnoticed there).
It sets `AppState::woke_at`, from which the health verdict and the node summaries count a
node's silence. The website skips it: the browser's computer may sleep, but the server kept
watching its nodes, and its server clock's offset may step. `set_ui_visible` carries `AppState.shown` too, from the page's
`visibilitychange` and from Zeal's `window_shown`, so a stray `visibilitychange` while the
window is in the tray does not start the ticks, and the last call has the state of now.

At startup the UI listens first and then fetches the node list (`list_nodes`) and
`get_update_info`, so no change falls between the two, and calls `set_ui_visible`; each
node, once the list brings it, fetches its status (`get_status`) and calls `set_ui_visible`
again, since a tick that came before the list was dropped. A node that leaves the list takes
its UI state with it: its signals, its effect and its status read still out live under a
reactive owner of its own, a root that no view's cleanup reaches, wherever the node was made
(a Leptos `on:` handler runs under its view's owner), and `AppState::apply_nodes` disposes of
it once the list, the selection and the tab no longer name the node (`NodeState::dispose`);
a log batch or a gap's lines that land later are dropped. The UI subscribes to the log of the
node whose Dashboard or Logs page is shown while the page is (`log_target`, `LogStreams` in
`ui/src/app.rs`, one call at a time, the last target winning), and of no other; the
subscription streams the retained history before live lines, so logs need no snapshot
request. A node switched away from keeps the lines and the analysis it received, and its
next subscription asks only for the lines after the last one it took in (`subscribe_logs`'
`since`, `Insights::next_seq`; `LogSubscription::from_seq` in the backend), so a show or a
return to its page does not bring the whole ring again; the analysis takes in only lines with
a `seq` above the last one it took in (`Insights::ingest`), so none counts twice. Once the
list is in, the UI calls `set_ui_visible` with whether the page is shown, which, shown, brings a tick
with every value. A status or a tick for a node the list has not brought yet is dropped;
that node's status read and its `set_ui_visible` cover it. A value that arrives while a
snapshot request is in flight is newer than the snapshot, so the UI drops a node's status
read once a `status` event has come for that node, and the list snapshot once a `nodes`
event has (for the updater: `update_info`; an `update_state` that arrives before any `update_info`
replaces the snapshot's state). Log batches are merged by `seq`, so their order does not matter.
`update_health_failed` may be emitted before the UI listens, so it is also in
`UpdateInfo.health_failure`, which the snapshot carries. A payload that does not deserialize is shown in
the UI's error banner (the first one per event or channel), not only logged.

**Launcher lines in the log stream.** The launcher's own decisions appear in the same
stream as zebrad's output (of the node they are about, see [Nodes](#nodes)), as
`LogLine`s with `stream: launcher`: the supervisor's notes
(`zebrad started (pid N)`, `stop requested (SIGTERM)`, `restarting zebrad in 4s`,
`not restarting zebrad (ConfigError)`; a Zakura node's name `zakurad`, the program of the
`Status::kind` its supervisor reports) and every `tracing` event at INFO or louder from
the rest of the launcher about the node (a configuration applied or rolled back, a
stale process handled, its post-update check), which the layer in `crates/launcher-core/src/logging.rs` forwards
through `RegistryHandle::note` to the node's `SupervisorHandle::note`. An event about no
node (an update check, startup) is left out by `RegistryHandle::note`: the launcher log
has it, and a copy in every node's ring and file would only crowd out the nodes' own
lines. Such a line has a `timestamp` from the launcher's clock
in zebrad's RFC 3339 UTC format, a `level`, the `tracing` `target`
(`launcher_core::supervisor` for the supervisor's notes, `launcher_core::apply` and so
on for the rest) and the `message` with the event's fields appended as `key=value`;
`spans` is empty. Forwarding never blocks a logging call: the layer puts the event on a
bounded queue with `try_send` and the queue feeds the actor the same way, so a flood
drops the newest launcher lines instead of stalling. Targets that log per batch
forwarded to the UI (`zeal::bridge`) are left out, or each line would log
another. The launcher log file on disk is unchanged (it keeps everything its `RUST_LOG`
filter admits); the zebrad log file gets the launcher lines in zebrad's line format
behind its `[launcher] ` marker. A message of several lines (a TOML parse error, a panic)
is one stamped line followed by continuation lines, each behind the marker on disk and
without timestamp, level or target in the stream, as zebrad's own multi-line messages are.

The updater UI: a header banner while an update is available, downloading, ready, counting
down (not dismissible) or installing (not dismissible), or failed; Zeal settings → Zeal updates with
the mode (stored as it changes), the updater's state in one line, "Check now" (every mode, Off included), the stale-check warning and the
post-update recovery panel (open logs; reset `zebrad.toml` with `reset_config` while
zebrad is stopped or failed, with the manual steps as a fallback while it runs, for the
node that did not come back, `UpdateHealthFailure.node`, else the selected node; the
releases page); and "Check for updates" on the dashboard's end-of-support banner once the
halt is under 14 days away or zebrad halted. Where `UpdateInfo.can_install` is false
(`.deb`, development builds) the UI offers "Open releases page" instead of Install.

**Spawning** happens on one dedicated, long-lived OS thread (the spawner,
`process::Spawner`) with `tokio::process::Command`, inside the runtime the pipes and exit
notifications are registered with. It must not be a tokio blocking-pool thread, because
Linux `PR_SET_PDEATHSIG` fires when the spawning *thread* exits. The registry starts one
spawner and gives it to every node's supervisor (`SupervisorConfig::spawner`), so every
node's parent-death signal follows that one thread, which lives as long as the registry;
a supervisor given none (the tests) starts a thread of its own. The spawner's task hands
each request to a thread that is not spawning. A spawn can hang: opening a program on a
drive or network share that stopped answering blocks in the kernel for minutes. So once
every thread has spent `SPAWN_STALL` (2 s) on one spawn and a request waits, the task starts
another thread, which lives as long, and no node's start waits behind another's.
`Spawner::spawned` counts the processes its threads spawned.

**Exit classification.** Reader tasks drain stdout and stderr to EOF before an exit is
classified (`logs::classify_exit`, then `finalize` in `supervisor/actor.rs`). The
deterministic causes are detected from the node's own lines, read in its implementation's
`LogDialect` (`logs::Detector`), and win over the exit code (zebrad exits 1 for a config
error and aborts with 134 for the panics, Zakura's panics unwind with 101, which alone say
little). A panic counts only if the node exits within `PANIC_EXIT_WITHIN` (10 s,
`SupervisorConfig::panic_exit_within`) of it, and then the first such panic: zebrad's panics
abort it at once, but Zakura catches those of the tasks it can drop, such as a peer's, and
runs on. A panic it outlives is neither the detail of a later exit (a stop, a kill by a
signal) nor, by its text, its class, which would refuse a restart, and it does not hide a
panic that ends the run, however soon after it that one comes (a run keeps its latest 16
panics until it outlives them). `ExitClass` has these variants:

| Class | Set when | Then |
| --- | --- | --- |
| `ConfigError` | stderr `Zebra could not load the provided configuration` (Zakura: `Zakura could not …`). Zakura also refuses a file it loaded: any `error: zakura fatal error:` line on stderr (its checks of the loaded file, `mining.miner_mesh` without the v2 stack say; Zakura prints that line only when it cannot start, where zebrad prints it also when a component fails to shut down), or its `shutting down Zakura due to an error` line saying `invalid state storage configuration:` or `block verification concurrency limits`; the exit's detail is Zakura's reason | `Failed`, not retried |
| `EosHalt` | panic `Zebra refuses to run` (Zakura: `Zakura refuses to run`) | `Failed`, not retried |
| `DbLocked` | panic `Database likely already open` (zebrad 7.0) or `is locked by another process` (7.1 on) | `Failed`, not retried |
| `DbOpenFailed` | Zakura's `shutting down Zakura due to an error` line saying `cannot open state database at`: Zakura gives that error for anything RocksDB refuses (a lock another process holds, a folder it cannot write, a broken database) and drops RocksDB's reason, so Zeal does not call it a lock | `Failed`, not retried |
| `PortInUse` | panic `... already in use` (on Windows `os error 10048` or `kind: AddrInUse`, since the OS text is localized) while opening a listener, or the `shutting down … due to an error` line saying so (ERROR from zebrad's light wallet listener, WARN from Zakura, whose QUIC listener ends this way), or the check before the spawn found one of the node's ports held (`spawned: false`; Zakura's QUIC port is probed over UDP) | `Failed`, not retried |
| `SpawnFailed` | the process could not be started, for example because the sidecar is missing (`spawned: false`) | `Failed`, not retried |
| `Crash` | any other exit the launcher did not ask for: non-zero code, signal or panic | `Backoff`: 1 s doubling to 60 s; `Failed{Crash}` after 5 crashes in 10 min |
| `Clean` | exit code 0, a kill by the launcher after the grace period (`detail: "killed by the launcher"`), or a stop's `SIGTERM` that ended zebrad before it handles signals (it does from just after `Starting zebrad`); a non-zero exit or panic during a requested stop keeps its own class and is still not restarted | `Stopped` |

In headless a `Failed` node is revived an hour later, doubling to a day, unless it failed for
its configuration or its end of support ([MULTI-NODE.md](MULTI-NODE.md#revive-after-a-give-up)).

`ExitInfo.spawned` is false for the two starts refused before anything ran, so the UI
reads them as "did not start": the class and the missing code alone would read like
zebrad's own port panic, which aborts it ("killed by a signal"). `SpawnFailed` drops that
note, since its class text, "zebrad could not be started", already says it.

The end-of-support warning (`Your Zebra release is too old`) is a log event
(`LogEvent::EosWarn`), not an exit class: zebrad keeps running and the UI shows a banner.
There is no disk-full class; a full disk ends the run as whatever zebrad does then,
normally `Crash`. The log lines these depend on are pinned by fixtures captured from real
zebrad; see
[`crates/launcher-core/tests/fixtures/README.md`](../crates/launcher-core/tests/fixtures/README.md).

**Spawn environment.** `zebrad -c <the node's zebrad.toml> start`, or `zakurad -c <the
node's zakura.toml> start` (`impls::Impl`). Every inherited `ZEBRA_*`, `ZAKURA_*` and
`ZEAL_*` variable, in any case, is removed with `env_remove` (never `env_clear`, which
would drop `PATH`, `HOME`, `SystemRoot` and `LOCALAPPDATA`): Zakura reads both prefixes
and fails on a key it does not know. `ZEBRA_TRACING__USE_COLOR=false` and
`ZEBRA_TRACING__FORCE_USE_COLOR=false` are forced (`ZAKURA_…` for Zakura);
`ZEBRA_TRACING__PROGRESS_BAR` and `ZEBRA_TRACING__LOG_FILE` are unset.

## Process control per OS

| | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Graceful stop | `SIGTERM` | `SIGTERM` | none: the Job Object is terminated at once |
| Escalation after the grace period (default 60 s) | `SIGKILL` to the process group, `wait()` | `SIGKILL` to the process group, `wait()` | `TerminateJobObject`, wait |
| Launcher exits | the exit flow stops zebrad first; `PR_SET_PDEATHSIG(SIGTERM)` covers a crash | the exit flow stops zebrad first; after a crash zebrad runs on until the next launch finds it through the pidfile | `KILL_ON_JOB_CLOSE` on the per-zebrad Job Object |
| Stale zebrad on start | pidfile | pidfile | pidfile |
| Process tree for resource monitoring ([RESOURCES.md](RESOURCES.md)) | from a `/proc` scan every 5 s: the root (checked once against the spawn time), its process group, children of members by parent link (started no earlier than the parent) and members seen before; read parent first | the same rules through libproc: the root, its process group (`proc_listpgrppids`), children of members by parent link (`proc_listchildpids`) and members seen before; `proc_pidinfo(PROC_PIDTASKALLINFO)` for the parent, group and start time, `PROC_PIDTBSDINFO` for a zombie | the job: its process list (`JobObjectBasicProcessIdList`, nested jobs included), each pid checked with `IsProcessInJob` and a zero wait; no parent links. The probe holds the job through a `Weak` for one read at a time, and dropping the run's handle terminates a kill-on-close job, so what is left in it dies at `finalize` even while a read holds the job |
| CPU, memory, disk I/O and counts of the tree | `stat` (utime + stime, and cutime + cstime of the reaped children), `status` (VmRSS, VmHWM), `io` (read_bytes, and write_bytes less cancelled_write_bytes, floored at 0: see [Disk I/O](RESOURCES.md#disk-io)), the entries of `fd`; the computer from `/proc/stat` and `/proc/meminfo` | `proc_pid_rusage(RUSAGE_INFO_V4)`: user + system time and the reaped children's (Mach ticks × `mach_timebase_info`; not read under Rosetta), the physical footprint and its lifetime peak, disk bytes (a departed member's are lost with it, as XNU rolls up none); threads from `PROC_PIDTASKALLINFO`, open files from `PROC_PIDLISTFDS`; the computer from `HOST_CPU_LOAD_INFO`, `HOST_VM_INFO64`, `hw.memsize`, `vm.swapusage` and `kern.memorystatus_vm_pressure_level` | CPU and all I/O from the job's `JobObjectBasicAndIoAccountingInformation`, exited processes included; per process `GetProcessTimes`, `K32GetProcessMemoryInfo` (working set, its peak, `PrivateUsage`), `GetProcessIoCounters` and `GetProcessHandleCount`, no threads; the computer from `GetSystemTimes` (one processor group only: above one, the computer's CPU is not read), `GetActiveProcessorCount` and `K32GetPerformanceInfo` (memory and commit) |

- **No graceful stop on Windows:** zebrad there only handles Ctrl-C, which a
  console-less GUI parent cannot deliver reliably, so a stop is a hard stop: zebrad is
  terminated without running its shutdown (no `stopping zebrad` lines). The supervisor
  reports it as `Status::stop_is_graceful` false, and the UI marks it "hard stop: zebrad gets
  no shutdown" in the Stopping verdict, the events and the node's details.
- **Windows Job Object:** one per zebrad, created with `CREATE_SUSPENDED` → assign →
  resume, as `zebra-test`'s `process_group/windows.rs` does. The launcher itself is never
  in a job (that would kill the NSIS updater and browsers it opened). `KILL_ON_JOB_CLOSE`
  is always set, so zebrad dies with the launcher, also after a crash. `CREATE_NO_WINDOW`
  is kept.
- **Stale process:** an orphan cannot be adopted, because its pipes are gone. On startup
  the user chooses "wait for it to exit" or "kill". While `Status.stale` shows it, the
  supervisor checks every second whether it is still alive and clears the field once it
  exits, also when it outlived the wait after "kill". After "kill" the start waits for the
  node's stop grace period for the process to be gone (on Unix it got `SIGTERM`), then
  kills it (`SIGKILL`) and waits up to 5 s more: on Windows, where `TerminateProcess` only starts the
  termination, until its process object is signaled, which follows the closing of its
  handles. The port check that follows then probes a port in use again for up to 2 s on
  Windows, which can refuse a port for a moment after the process that held it ended; on
  Unix the process's sockets are closed by the time it is gone, so it does not wait.
- **AppImage:** a node's selected channel sidecar is copied out of the FUSE mount into a
  channel- and launcher-version-specific app data directory and run from there, so zebrad
  survives the mount going away. A channel is found and copied once while Zeal runs, at
  its first start or diagnostics copy. An identical existing copy is reused after a
  content comparison, and cleanup for one channel leaves the other channels' copies
  intact. Each copy is written to a temporary file of its own and renamed into place, so
  nodes on one channel that start at once never write the same file.

### Measured shutdown times

`zebrad 7.0.0-rc.0` (release build, Linux x86_64 under WSL2, 2026-10-23), from `SIGTERM`
to process exit, timed with `date +%s%N`, two runs each:

| Node | Run 1 | Run 2 | Exit code |
| --- | --- | --- | --- |
| Regtest, idle, RPC open for 10 s | 8 ms | 8 ms | 0 |
| Testnet, default peers, ~90 s into its initial checkpoint sync (tips at heights 39 600 and 10 400) | 37 ms | 34 ms | 0 |

In every run zebrad logged `received SIGTERM, starting shutdown`, `shutting down Zebra`
and `stopping zebrad`, and none came near zebrad's 20 s task shutdown timeout. The 60 s
stop grace therefore only matters for a zebrad that hangs. Not measured yet: a node at
the chain tip with a large non-finalized state, and macOS and Windows. The opt-in
contract tests in `crates/launcher-core/tests/real_zebrad.rs` print the stop time of
every run (see [DEVELOPMENT.md](DEVELOPMENT.md#real-zebrad-contract-tests)).

## Config protocol

The launcher writes a **minimal** `zebrad.toml` for each node: the keys it manages plus
the user's edits, never full `zebrad generate` output. Every zebrad section is
`deny_unknown_fields`, so a stale defaulted key would break the next zebrad bump. The
managed keys carry the node's own network, ports, cookie and state folder, so two nodes
never share a port, a folder, a cookie or a peer cache (`NodeSpec::managed_keys`).

| Managed key | Value |
| --- | --- |
| `network.network` | the node's network, chosen at first run for the first node |
| the port of `network.listen_addr` | the node's P2P port (8233, or 18233 on Testnet, for a single node); the address stays as the user wrote it, and the key is written only when the port differs from the one zebrad uses without it, so a file that never set it is left as it is |
| `network.cache_dir` | the node's own folder, where zebrad keeps `network/<net>.peers`; left as written for a node that kept its own value from before (`PeerCache::Kept`, see [Nodes](#nodes)) |
| `rpc.listen_addr` | `127.0.0.1:<the node's RPC port>`: `8232` (`18232` on Testnet) for a single node |
| `rpc.enable_cookie_auth` | `true` |
| `rpc.cookie_dir` | the node's `rpc` folder: `<app_local_data_dir>/rpc` for the first node |
| `metrics.endpoint_addr` | `127.0.0.1:<the node's metrics port>`: `9999` for a single node |
| `health.listen_addr` | `127.0.0.1:<the node's health port>`: `8080` (`18080` on Testnet) for a single node; the monitor reads `/ready` there |
| `health.enforce_on_test_networks` | `true`, so `/ready` on Testnet says whether the node is synced too |
| `state.cache_dir` | `<the node's data folder>/state` |
| `zcashd_compat.enabled` | forced off (unsupported): an edit that turns it on is refused, and a file that turns it on is set back to `false` before each start; a file without it gets none |
| `network.identity_dir` | Zakura only: `<the node's folder>/identity`, so nodes do not share an iroh key |
| `network.zakura.listen_addr` | Zakura only: `0.0.0.0:<the node's QUIC port>` |
| `state.storage_mode` | Zakura only: `"pruned"` for a node pruned when it was added, `"archive"` otherwise, so an edit cannot prune a node whose status says it keeps every block |

**Configuration form.** The config editor (a node's Settings → Advanced) shows every key of the bundled zebrad's
`zebrad.toml` as a form beside the file itself (`ui/src/config_form.rs`, schema in
`ui/src/config_form/schema.rs`: section, kind,
default, control and a plain-words explanation for the tooltip, derived from zebrad's doc
comments at the pinned commit). The form reads the file with `toml_edit`, shows a field's
value or its default, validates per kind (bounds, loopback addresses, humantime durations,
peer lists) and renders only the changed keys back into the same document, so comments and
unknown keys survive and a field reset to its default is removed from the file. Managed
keys and the keys the launcher forces through environment variables are read-only. The form
and the text view edit one draft; saving goes through `apply_config`, with conflict
detection and rollback. A unit test pins the schema to the `zebrad generate`
fixture, so a zebrad bump that adds, removes or re-defaults a key fails `cargo test -p ui`
until the schema is updated. A Zakura node's `zakura.toml` is edited as text only, in a pane as
wide as the page, under its own name and Zakura's program: the form's zebrad fields neither
check, count nor rewrite it, its changes are counted by its text, and `apply_config` checks
it on save.

The managed keys are launcher-owned: the supervisor and the RPC monitor rely on them.
`config::ensure` brings them up to date for every node at launch, before every spawn
of zebrad (below), and when the node's network or data folder changes, or its ports while it
is stopped, and `config::begin_apply_with_managed` overrides
any edit to them before saving, so the editor cannot change them; they change only
through the launcher (the network and the data folder chosen at first run or in
Settings, the ports given to a node when it is added).

Applying an edit:

1. `read_config` returns the text and a compare-and-swap token.
2. `apply_config` checks TOML syntax and the token, so an external edit is never silently
   overwritten. It refuses non-loopback RPC (including the indexer and lightwalletd
   listeners), metrics or health addresses and cookie auth off. It writes atomically (temp file + rename, `.bak` kept) and sets a pending-apply
   marker. A `zebrad.toml` that is a symbolic link (kept in a dotfiles folder, say) stays
   one: this save, `ensure` and a rollback write the file it leads to. On Unix every
   write keeps the file's mode, so a `zakura.toml` made owner-only (`chmod 600`) for its
   inline `zakura_node_secret_key` stays so, and its `.bak`, `.abandoned` and
   `.before-reset` copies get that mode too.
3. If zebrad is not running (stopped, or failed and waiting for the user), the new file
   is committed and read on the next start. While zebrad is stopping the save is refused
   (`busy`), since a restart, or a start asked for meanwhile, would run the new file with
   no rollback. Otherwise zebrad restarts gracefully, and the save waits as long as the
   start does: until its RPC answers, or 30 s with zebrad still starting (both `applied`). On
   `ConfigError`, or a `PortInUse` exit (zebrad could not bind a port the file names, so every
   later start would fail the same way), the `.bak` is restored, zebrad is restarted, and the UI shows the exit's
   detail, the node's refusal (from its stderr, or the reason on Zakura's `shutting down`
   line for its storage-mode and verification-limit checks), plus "rolled back". A start refused before anything ran (a port taken, a stale
   zebrad, a spawn that failed), or cancelled by a stop sent before zebrad finished starting,
   restores the `.bak` without a restart: the save fails with `not_started` and the reason,
   and the editor keeps the draft. Any other failed start
   keeps the new file, which zebrad got past loading and checking (outcome `not_started`). A launcher
   exit during the restart restores the `.bak` too, since zebrad never loaded the new
   file. A crash mid-apply rolls back on the next launch via the marker. Both ways the interrupted file is kept as
   `zebrad.toml.abandoned`, and a line in the node's log names it (the first node's
   rollback runs before the node list is read, and is logged once the list says which
   node uses the launcher's own files: `runtime::recover_launcher_node`).

`reset_config` (Settings → Advanced → "Reset to managed defaults", and the post-update recovery
panel; `RegistryHandle::reset_config`) replaces the file with the minimal one
`config::ensure` creates, keeping the old file as `zebrad.toml.before-reset` (only the next
reset replaces it, so the saves that put settings back keep it), and returns the new
`ConfigDocument`. It runs only while zebrad is `Stopped` or `Failed`, holding the
data-change gate (see below) so zebrad cannot start meanwhile, and refuses while an apply
is in flight. A marker an apply left behind (its rollback or commit failed) is recovered
first, as at launch, by the next reset or apply, so neither is refused until a relaunch.
The new file has the node's own peer cache, and a node that kept its own value is saved as
`peer_cache: own`.

A bundled zebrad version change is not special-cased: the next start runs the existing
file against the new zebrad, and a key the new version rejects fails that start as
`ConfigError`, for the user to fix in the config editor. `PortInUse` is not remediated either:
the start fails, the launcher does not retry, and a node's ports cannot be moved in the
launcher yet (except with its network), so the user frees the port
([TROUBLESHOOTING.md](TROUBLESHOOTING.md#a-port-is-already-in-use)). The RPC monitor polls
the node's RPC address (`Status.rpc_addr`, from its port), which is the managed one.

Launcher settings live in `launcher.json` (schema version 5), owned by a settings actor
that is the file's only writer: the launcher's own settings (updates, close to tray,
Grafana, appearance, the first-run marker) at the top level and the nodes in a `nodes`
list, which the registry saves through it (`SettingsHandle::save_nodes`; a list that
breaks the rules of `nodes::check_list`, such as a repeated id, is refused, and a file
with one counts as corrupt; a port a file gives twice is dropped from the later node instead,
and the registry gives that role a free one, as is a second port of one role or one of a role
the node's kind does not listen on). A file from a newer Zeal, with a `schema_version` above this
one's, is not read at all: `SettingsStore::open` fails with `SettingsError::Newer`, the startup
dialog says so, and the file stays as it is, so going back to an older Zeal never resets the
node list. This build writes its own version whatever it loaded, so the version rises whenever
a save may hold a value an older Zeal cannot parse: 4 for the release and picked-file programs,
5 for the health port every node gets. Before that first save, `SettingsStore::open` keeps a
file of an older version as it was, as `launcher.json.v<version>` (replacing a copy from an
earlier upgrade from that version), for going back to a Zeal that cannot read the new one
([TROUBLESHOOTING.md](TROUBLESHOOTING.md#going-back-to-an-older-zeal)). Unknown top-level keys are ignored, so the `public` section
of a development build's file still loads and is dropped by the next save. A leading UTF-8 byte order mark, which
Windows PowerShell 5.1 and Notepad's "UTF-8 with BOM" save, is skipped too, and the next save leaves it out. A
`launcher.json` that is a symbolic link stays one: saves write the file it leads to. As it holds the
webhook and heartbeat URLs, on Unix it, its temporary file and its `.v<version>` and `.corrupt`
copies are owner-only (`fsutil::write_private`, `make_private`): a save makes a file that gives its
group or others any access 0600, logged once without the URL (or, on a file system that does not keep modes, where the
mode read back still gives them access, a warning that says so once per process), and keeps a stricter mode. `set_settings` saves everything the UI sends except
`first_run_done`, which it keeps as stored: only `complete_first_run` sets it. A
`launcher.json` older than schema version 2 (or without a `schema_version`) predates the
first-run flow: `SettingsStore::open` sets `first_run_done`, so upgrading users keep
their autostart. A version 2 file ran one node: its `network`, `data_dir`,
`start_node_on_launch` and `stop_grace_secs` become the first node, `zebrad-<network>`,
in the launcher's own locations and with the ports it has always used (the P2P one as its
`zebrad.toml` gives it), so its managed keys are the ones that file already has and
nothing moves; the one key added is `network.cache_dir`, a peer cache of its own, unless
the file sets `false` or a folder (see [Nodes](#nodes)). A migrated file is written back. Without a file,
`first_run_done` starts false and the list holds the first node on Mainnet, which the
first run may move to Testnet.

## First run and node data

`launcher-core/src/firstrun.rs` holds the Tauri-free logic, tested with temporary
directories; the commands in `src-tauri/src/commands.rs` call it off the async runtime.

| Command | Returns | Does |
| --- | --- | --- |
| `get_first_run_info` | `FirstRunInfo` | first run until `settings.first_run_done`; the default data dir and its free space (`statvfs` / `GetDiskFreeSpaceExW`, at the nearest existing ancestor) |
| `pick_data_dir` | `Option<String>` | the native folder picker |
| `pick_program` | `Option<String>` | the native file picker, for a node's program |
| `check_program(kind, path)` | `String` (the version) | `impls::check_program`: runs a picked file with `--version` as `add_node` and `update_node` do, and gives its version or why a node of `kind` cannot take it |
| `list_releases(kind)` | `Vec<ReleaseInfo>` | the kind's window and every release with a state (Listed, Downloading, Verified, Failed, Rejected, Unsupported), newest first; empty off Linux |
| `fetch_release(kind, tag)` | `()` | downloads and verifies a release unless it is kept (any tag that verifies, a Zebra beta too); off Linux "Zebra and Zakura publish Linux binaries only" |
| `refresh_releases` | `()` | fetches the release lists from GitHub now, then cleans up; fails with each kind whose list was not fetched and why (a 403 rate limit, no network); the lists are then fetched again after 5 min, 30 min, then every 2 h until they are |
| `choose_data_dir(node, path)` | `NodeDataDirChoice` | checks `path` is absolute and writable, that a `state` folder in it holds only a node's chain state (deleting the node's data deletes it whole), and that it is not another node's; saves it as the node's data folder (its default restores the default), rewrites its `state.cache_dir`; returns the node and the free space, the UI decides whether to warn |
| `free_space(path)` | `Option<u64>` | read-only: the free space at `path` or its nearest existing ancestor; `None` for a relative path, when nothing of it exists, or when it cannot be read. Never creates or saves anything; the wizard and Settings use it for a folder chosen earlier. Settings stays mounted, so it reads it each time its page comes on screen, and while it is, when the folder changes or Delete node data ends |
| `node_ids_with_files` | `Vec<NodeId>` | read-only: the ids whose folder is in `<app data>/nodes` (`nodes::ids_with_files`), which `add_node` gives no new node, so a removed node's kept folder holds its id back; the add-node dialog reads them each time it opens and shows the id and folder `add_node` gives, not a kept one; nothing when the folder cannot be read |
| `delete_node_data(node)` | `u64` (bytes freed) | through `RegistryHandle::delete_data`: refused, with nothing deleted, while the node's pid file names a live zebrad from an earlier launcher run (on macOS one outlives a force quit), which has the chain open, so the deletion would free none of its space (the error names the node's program, zakurad for a Zakura node, and its pid); otherwise removes the node's `<data folder>/state` (a `state` link with the folder it leads to, or alone when that folder is gone), and only inside the launcher's data dir or the node's data folder; the state is renamed to `state.deleting` next to it first, so a quit, a crash or a file that cannot be removed leaves no partly deleted state for zebrad, and the next launch (in the background, next to every node's state, the launcher's own, those in every folder under `<app data>/nodes`, and those of removals `deleting.json` names) or the next deletion removes what was left there; a chain on a disk of its own, mounted at the state (or where a `state` link leads) or at zebrad's database folder `state/state`, is emptied where it is instead (but for the `lost+found` at the top of the disk, which belongs to the filesystem and only root can delete) and stays mounted, as a mount point cannot be renamed and one below the state would move into `state.deleting` with it, leaving zebrad's next start to make its chain on another disk; the bytes are 0 (unknown), never from a walk of the whole state. Then the Alerts task forgets the node's sync record, so its next start is a first start (what it raised stays raised), and the history recorder forgets the node's stored history (`history/`, `node.json`, `runs.jsonl`; `RecMsg::Forget`), so its counters start again from 0; a history that cannot be deleted fails the call after the state went. A deletion that fails once the state was renamed (the rest stays in `state.deleting`) forgets the node and its history all the same, then fails. A node whose data folder is missing (its disk unplugged, or the mount or share it is in not mounted) fails it with nothing deleted, its history included, rather than freeing 0 bytes: the chain on that disk stays. A data folder that is itself a mount point is an empty folder while unmounted, so it is not caught: the call frees 0 bytes and forgets the history |
| `copy_diagnostics` | `String` | versions, OS, the resolved zebrad binary, settings (URL credentials redacted), the updater record and pending-update marker, the launcher log, and for every node its spec, the stop grace in effect and in its settings, status (with any stale zebrad), node statistics, the problem of Zeal's RPC calls to it, its newest resource sample, `zebrad.toml` and the last 200 lines of its log (the values of credential keys redacted in both), then the computer's newest sample; structured values as pretty JSON; never the RPC cookie |
| `complete_first_run` | `()` | sets `first_run_done`; from then on the nodes that start at launch do |

No node is started before the first run is complete: `firstrun::start_allowed` is the
one rule, checked at launch, by the tray (whose Start item stays disabled until then) and
by every start (`NodeHandle::start`: `start_node`, `start_node_killing_stale`,
`restart_node`). A start then takes a start permit, is refused while a config apply holds
the config permit ("try again"), and resolves the node's program with
the registry's resolver. The result goes to the supervisor
(`SupervisorHandle::set_command`) with the program it came from, which each run's status
names from its spawn (`Status.program`). The supervisor runs it from the next spawn on,
crash restarts and the restart of `apply_config` included; a program that does not
resolve fails the spawn as `SpawnFailed`, marked as never run, with the reason. A program saved meanwhile
sends its own; a start that resolved the spec before it then resolves and sends again, so
the last program the supervisor gets is the saved one's. Right before every spawn,
crash restarts included, the supervisor runs the step its runtime gave it
(`SupervisorConfig::before_spawn`). It reads the node's spec once, writes its managed keys
into `zebrad.toml` again (`config::ensure`), so a key edited on disk, even while zebrad ran,
does not reach zebrad, and returns the addresses zebrad will listen on: the supervisor checks
them and the run records them, so a run never pairs a file with another reading's ports. It
takes the config permit for the write and skips it while another writer holds it (a config
apply writing the file), except in the apply's own starts (`StartOptions::holds_config`),
which write nothing meanwhile. A node's runtime is
made without resolving anything, so a release not downloaded yet does not keep Zeal from
opening. The data commands run only while their node is `Stopped` or `Failed`.
Each node's gates (`launcher_core::gates::NodeGates`) keep them apart from starts: each
start (UI, tray, launch, the restart inside `apply_config`) holds one permit until it
finishes, and a data change holds all of them, so zebrad cannot start while its state is
being moved or deleted. A removal holds all of them whatever the phase, so nothing starts
the node while it is stopped and removed.

## Window, tray and exit

```text
tray menu: Show | Start zebrad | Stop zebrad | Quit      tooltip: "Zeal: zebrad running"
  (one Zakura node: Start zakurad | Stop zakurad          tooltip: "Zeal: zakurad running")
  (several nodes: Show | Start all | Stop all | Quit     tooltip: "Zeal: 2 running, 1 stopped")
window close --(close_to_tray && tray exists && a second launch reaches Zeal)--> hide; the
  nodes keep running, and the ticks and herd events wait until the window is shown again
            '--(otherwise)--> last window closed -> ExitRequested
SIGTERM (logout, shutdown, kill) / SIGINT / SIGHUP on Linux and macOS -> app.exit(0) ->
  ExitRequested, as the tray's Quit; SIGINT and SIGHUP that Zeal started with ignored
  (`nohup zeal &`) stay ignored
Quit / ExitRequested -> prevent_exit -> wait for an update install that is replacing the
  launcher's files, capped at 120 s (no install begins any more) -> registry.shutdown():
  every node side by side, each within its own stop grace, capped at the longest
  max(grace + 10 s, 70 s) -> the history recorder's flush, capped at 10 s -> exit
Show / second launch (single-instance) / macOS dock -> show + focus the window
second launch / macOS dock while quitting -> exit::restart: Zeal starts again after the exit
second launch / macOS dock with no app state (startup running or failed) -> window left as is
```

- The tray is built in `setup` (`src-tauri/src/tray.rs`) and follows the registry's
  summaries: Start (all) starts every node that is stopped or failed, Stop (all) stops
  every node that runs; a node whose start downloads its release counts as starting
  (`tray::shown_phase`), so Stop ends that start and Start leaves it. A node whose start was
  refused because a zebrad from an earlier run still holds it (`NodeSummary::stale`) is
  blocked (`tray::is_blocked`): Start leaves it, and the tooltip counts it on its own
  ("Zeal: 1 running, 0 stopped, 2 blocked by an earlier run"), or reads "Zeal: an earlier
  zebrad is still running" when it is the only node. Otherwise, with one node the items and
  the tooltip read as they always did. Texts for one node name its program
  (`NodeKind::program`), so a Zakura node's read "Start zakurad", "Zeal: zakurad running" and
  "Zeal: an earlier zakurad is still running".
  Submenus per node come later. On Linux it is
  libayatana-appindicator: menu only, no click events, no tooltip. If the library is
  missing (it panics; `launcher_core::panics::catch_expected` catches it, and the panic
  hook leaves it out of the log, where it would read as a launcher crash) the tray is
  skipped with a warning, `AppState::tray_ready` stays false and closing the window quits.
  The library builds the icon even where no desktop draws it, so a hidden window may come
  back only through a second launch, which on Linux reaches Zeal over the session D-Bus.
  `tray_ready` is therefore set only once `launcher_core::instance::relaunch_reaches_this_zeal`
  connected to that bus (within 5 s; always on Windows and macOS): without one (WSL without
  systemd) closing the window quits, with a warning in the log.
- The exit flow (`src-tauri/src/exit.rs`) runs once, guarded by atomics
  (`launcher_core::exit::ExitGuard`): a second exit request passes through once the
  shutdown finished; `RunEvent::Exit` blocks on the shutdown as a last resort. On macOS,
  where Cmd+Q and the Dock's Quit end the event loop without an exit request, that wait
  for an update install is capped at 5 s: it blocks the main thread, which an install
  that needs admin rights waits for, so a longer wait would only freeze Zeal. Tauri does
  not let its restart request be prevented, so a restart (the updater's after an install,
  or a second launch while quitting) goes through `exit::restart` instead: the same flow,
  which asks Tauri for the restart once the nodes stopped.
- One Zeal runs per user. The single-instance plugin hands a second launch to the
  running Zeal, which shows its window. On Linux the plugin needs a session D-Bus and
  lets the second launch run without one, so startup also takes an exclusive lock on
  `<config>/zeal.lock` (`launcher_core::instance`) before it reads anything, and refuses
  to start while another Zeal holds it. A restart, or a launch while Zeal quits, waits up
  to 5 s for the old Zeal to let go, and then as long as the quitting Zeal's mark says (at
  most 2 h): every shutdown, a restart's included, first writes `quitting <secs>` into the
  lock file, the sum of its caps (`InstanceLock::mark_quitting`). So without a session
  D-Bus, a second launch while quitting starts once the old Zeal exits, as the plugin's
  restart does where it hands the launch over. Windows keeps a locked file from being read,
  so there a restart waits the 5 s only, and the plugin hands every other launch over
  anyway. The next Zeal to take the lock empties the file, and a launch waiting on the
  mark stops as soon as it is gone, so of two launches while quitting the one that loses
  the race is refused once the other starts. A second shutdown (`RunEvent::Exit`) writes
  its mark over the first, so the file is never empty meanwhile. The startup runs on the
  event loop, which sees no exit until it is done, so a quit signal (SIGTERM, SIGINT,
  SIGHUP) meanwhile ends that wait at once (`instance::claim_unless_quit`), and one that
  comes later in the startup keeps the nodes set to start at launch from starting.
- If startup fails (paths, another Zeal running, settings, supervisor), the window is
  hidden and a native error dialog names the error (for a directory that cannot be
  created, that directory) and the log directory, except for a paths error, which comes
  before the log is opened; dismissing it
  exits with code 1, and so does a dialog that could not be shown or got no answer within
  60 s. A second launch or a dock click meanwhile leaves the window hidden
  (`launcher_core::exit::Relaunch::of`): startup made no app state, so every command in it
  would fail with "state not managed", and closing it would end Zeal before the dialog was
  read. A
  `zebrad.toml` that cannot be updated is not fatal: zebrad reports it and the editor can
  fix it. Nor is a node's `zebrad.log` that cannot be opened: that node's output stays in
  memory only, and its log's first line says why.

## Status and metrics

Each node has its own RPC monitor and metrics poller, which follow its supervisor's
status. The monitor makes one `RpcClient` for each run and publishes it as
`NodeHandle.rpc` (`watch<Option<RpcClient>>`, `None` while the node is not running); the
herd's probes use its clones. Every request Zeal sends a node, the metrics poller's reads
and `/ready` included, adds to `NodeHandle.requests`, an `AtomicU64` kept across the node's
runs.
`monitor.rs` polls zebrad's RPC in tiers, each on its own `Cadence` and time limit and apart
from the others, so a slow or failing call holds up no other tier (`Cadence::default`: the
tip every 10 s, every 2 s early in a start; `getinfo`, `getmempoolinfo` and `/ready` every
minute; `getdeprecationinfo` hourly, on Mainnet only). zebrad dates its end of support from its own
tip, so `eos_from` moves the date earlier by the node's lag, and a node with no tip yet gets
no date (`end_of_support`). Neither does a node more than 4 weeks behind its estimated height
(`MAX_DATED_LAG`), such as a first sync, which is not asked until it catches up to that:
zebrad projects the estimate from its tip block's time at target spacing, and the chain has
run about 0.5 % slower, so from a tip months or years old the estimate is days past the
network's height and the date would be days early, often "End of support reached". The
dashboard's countdown, the health verdict and the updater's `eos_within` read the corrected
date. The monitor publishes
`watch<Option<NodeStats>>`
(`best`, the best block's height and hash from one state read, which the herd compares;
`warning`, zebrad's own `getinfo.errors`; `ready`, whether `/ready` last answered 200)
and `watch<Option<NodeDetails>>`. `/ready` is asked only while the node is `Running` with a
health address (`Status.health_addr`, from its health port), through the run's client
(`RpcClient::ready`), which reads the status and never the body; `ready` is `None` for a node
without a health port and until the first answer. A failed `/ready` keeps the last answer and
is no RPC problem. Only the tip is asked until it answers, and its first
answer in a `Starting` run makes the run `Running` (**Readiness** under
[Supervisor](#supervisor)); both appear once
`getinfo` has answered and `getmempoolinfo` has come back, both asked then: a failed `getinfo`
would show 0 peers and no version, so they wait for one that answers (a zebrad without the
method shows them without). A tier that fails keeps the
values it last answered, and only the tip's answers refresh `updated_at`. The first failed
call of any tier sets `watch<Option<RpcProblem>>` (`NodeHandle.rpc_error`: the newest error's
text and kind, since when, and how many calls failed), which the next answer of the tip
clears. The status strip, the verdict's RPC rules, the summary and the diagnostics read the
problem, while zebrad's `warning` shows as zebrad's own, never as an RPC error.
While its network's perf plan probes a `Running` node, the monitor runs a prober
(`perf.rs`, [PERF.md](PERF.md)) that asks `getbestblockheightandhash` on a grid every node
shares and `getblock` once per new block, and publishes `watch<ProbeTip>`. While the probes
answer, the monitor asks the tip once per block (after its `getblock`) and at least every
minute, and refreshes `updated_at` from them. A failing probe changes nothing it publishes: the
tip goes back to its usual cadence until a probe answers again, and the prober backs off
([PERF.md](PERF.md#the-monitor-while-a-node-is-probed)).
The peer list is no tier: PeerWatch (`peers.rs`, [PEERS.md](PEERS.md)) asks every `Running`
node for it (`getpeerinfo`) once a minute through the run's client, so the call counts on
`NodeHandle.requests`. It keeps each node's latest list, its addresses canonical and its user
agents printable ASCII, sorted by address, and publishes a `PeerSample` per node: the list's
inbound and outbound sizes and the run's joins and departures in each direction, counted from
one list to the next. The first list of a run counts no joins; a node that stops loses its
list without counting departures; after three failed polls in a row the counts are marked
stale and the list is dropped. Each sample also carries the list's `PeerCounts`, numbers only.
`get_peers {query}` compares the lists of a network's first 8 `Running` nodes by IP, within 5 s
and from memory: `peers/report.rs` builds a `PeersReport` of each IP-membership mask's count,
each node's counts, and for the desktop the group prefixes and top agents
([PEERS.md](PEERS.md#comparing-nodes)). With `set: book` it compares address books
(`peers/book.rs`): it starts a `getnodeaddresses` fetch for each compared node whose
last one is 5 min old, one at a time and for the latest book report's nodes only, answers with the books it holds, and drops a book 10 min
after a book view last asked ([PEERS.md](PEERS.md#address-books)).
`get_node_peers` answers from the list within 5 s, `None`
while the node is not `Running` and before its run's first list, and no tick carries it: the
Dashboard asks every 60 s while it shows a running node in a visible window (below). Peer
addresses and agents are never logged: errors are logged by kind, and the actor and each
call run under `panics::catch_expected`, so the panic hook logs no message of theirs.
`metrics.rs` parses the Prometheus text exposition format and `metrics/poller.rs` reads
zebrad's `/metrics` page every 30 s while it runs (`METRICS_INTERVAL` in
`launcher_types::metrics`, which the Disk tile's "every 30 s" is built from), publishing
`watch<Option<MetricsSnapshot>>` with the families in `KEPT_FAMILIES`
(`launcher_types::metrics`), the ones the UI reads, and their samples as exported
(`pool_num_ready`; zebrad registers dotted names and its exporter writes underscores), except
the failed TCP handshakes, which keep only their total: about 1 KB as JSON where the whole page
is 17 KB, plus the address book's gauges, the failed handshakes by reason and the successful
ones' seconds and count, read before that filter into `peers`
(`launcher_types::peers::PeerGauges`, about 30 B), `turned_away` and `handshake`
([PEERS.md](PEERS.md#handshakes));
the snapshot is `None` while zebrad is not running and after three failed reads in a
row. That feeds the status strip and the dashboard, the primary metrics view;
`OpenTarget::MetricsEndpoint` opens the raw page in the browser. Grafana is optional and
run by the user, embedded in its own tab; see [GRAFANA.md](GRAFANA.md).

**RPC client.** `rpc.rs` decodes each response in one typed pass (`Envelope<T>`; a null
result decodes into an `Option`). Every request carries its own timeout: `REQUEST_TIMEOUT`
(10 s), or another one through `call_timeout`. An `RpcClient` is `Clone` and `'static`, and
its clones share one reqwest client, whose pool keeps connections alive between calls, and
the `Authorization` header in a `watch`: the cookie file is read on the first call that
needs it (calls that need it at once share that read) and again when zebrad answers `401`
or an empty body (`RpcError::EmptyResponse`), or the request fails other than by timing
out; the call is then repeated once if the cookie changed, and every clone sends the new
one. `cookie_reads()` counts the reads, for tests. Answers are untrusted, so every body is
capped at 1 MiB (`BODY_CAP`), or 4 MiB for `getnodeaddresses` (`BOOK_BODY_CAP`): a longer
Content-Length is refused unread, and a streamed body is counted as it arrives. Either way
the call fails with `RpcError::TooLarge`, which never re-reads the cookie. Peer lists decode
through `Bounded<T, N>`, which keeps the first N entries and skips the rest unread, setting
`truncated`: 1,000 for `getpeerinfo`, whose `addr` is required, and 5,001 for
`getnodeaddresses`, whose `address` and `port` are; a verbose ask whose every entry has a
state is a full book, which is cut to 5,000. `get_node_addresses`
asks `[0, null, true]` for the whole address book with states (Zebra PR #12847), or `[0]`
for the addresses the node gossips. A node without `verbose` ignores it and answers the
gossiped list, which has no `connection_state`. The `Debug` of `Peer`, `NodeAddress` and
`PeerInfo` prints no address and no user agent.

**Resources.** `resources.rs` measures zebrad's process tree and the computer
([RESOURCES.md](RESOURCES.md)). One ResourceHub (`resources/hub.rs`) samples every node: the
registry starts it (`RegistryHandle::hub` returns it), and
each node's runtime tracks the node on it with the node's spec watch and its supervisor's
probe watch. From a run's spawn until the run is finalized, the hub reads that tree at once,
then on its shared tick every 5 s, when one `Reader::trees` call reads every node's tree (on
Linux from one `/proc` scan, listing the `fd` folders every 6th tick), and publishes each
node's `watch<Option<NodeResources>>` (`None` between runs); unlike the RPC monitor and the
metrics poller it does not wait for `Running`. On Linux it also takes each run's final
reading, when the supervisor asks while it holds the exited zebrad unreaped: the zombie's
CPU times and the I/O its exit reported, so a run's last seconds count (RESOURCES.md, "Final
reading"); `runtime::spawn` makes that channel before the supervisor exists, and gives the hub
its requests when it tracks the node. When the hub withdraws a node's sample, or replaces it with
a newer run's, it first publishes that sample as the run's last
(`watch<Option<NodeResources>>`, `NodeHandle.ended`), for the tick, which reads the samples
only every 5 s. It names the node in what it logs from the
spec watch, so a node the first run renames logs under its new id. In the same call it reads
Zeal's own process, from the hub's start, into `HubHandle::zeal` (RESOURCES.md, "Zeal's own
row"): without the nodes' trees and Zeal's rollup on every platform, and on Linux without
the I/O of the nodes Zeal reaped; not measured on Windows. `MachineSampler` reads the computer's CPU and memory every 5 s into
`watch<Option<MachineResources>>`, and every 60 s, and whenever the registry's data folders
change (`RegistryHandle::watch_data_dirs`), the volumes that hold them (`firstrun::volume`:
`statvfs` and the mount point on Unix, `GetDiskFreeSpaceExW` and `GetVolumePathNameW` of
the folder with its links resolved on Windows), one read at a time for each folder, each on a task of its own, since a dead
network mount can hang it: a hung folder keeps its last reading, with its time, and the
other folders' readings go on.
Each read is a
`spawn_blocking` task that takes its inputs by value and returns an owned reading, and the
hub and the machine sampler are actors that own their state. `resources/fold.rs` keeps the tree's totals
continuous across exits: each live process counts its own CPU and its reaped children's,
and a process that left without reaching a live member's rollup moves its last-seen
counters to a lost total; the published totals never fall within a run. A read that spans
a probe change is dropped, failures are logged once per run, and a reader panic stops
sampling that node until its next run; each tick logs its read time at debug (about 4 µs per process
on the computer: 0.6 ms for 150 processes, 11 ms for 2,600). Linux reads `/proc`
(`resources/linux.rs`, no `unsafe`), macOS libproc and Mach's host statistics
(`resources/macos.rs`), and Windows the node's job and a few calls per process
(`resources/windows.rs`, with the job's queries in `process/windows.rs`); `unsafe` sits only
around those OS calls. The fold's rule for a departed member follows the OS: Linux rolls a
reaped child's CPU and I/O into its parent, macOS only its CPU, and on Windows the job's
totals replace the sum; a member missing from readings and back within a minute (XNU may
refuse an exiting process while it tears it down) had not left. On other platforms the hub and the machine sampler publish `None` and the dashboard's
Resources card stays hidden.

**History.** The history recorder (`crates/launcher-core/src/recorder.rs`, RESOURCES.md, "The
Recorder thread") is one OS thread, `zeal-recorder`, that every 10 s borrows every node's
watches (`recorder::NodeFeed`), Zeal's row and the computer's, and stores one row of each,
with lifetime counters, in tier files in the node's data folder (`<data>/zeal/history` and
`<data>/zeal/machine` for Zeal and the computer), with `node.json` and `runs.jsonl` per
series. `start` (`crates/launcher-core/src/zeal.rs`) makes its std `mpsc` channel before the registry, whose hub
(`RegistryConfig::recorder`) sends it each run's close (`RecMsg::RunClosed`, once per run,
`exact` after the run's final reading, and before any sample of the next run) and the memory
of every sample (`RecMsg::Memory`). The thread publishes `watch<Arc<Latest>>`: each series'
row and its rows from 1 minute, 10 minutes and a day before, and since when a write has
been failing. It appends its buffered rows every 5 minutes (each append dirties a page of
each tier file again, so appending every minute cost the disk about 12 times the rows' bytes);
the exit flow flushes it once the nodes stopped (`RecorderHandle::flush`: a last row, the
closed runs, every file written, those of the last 5 minutes synced). It answers chart series as they are asked for
(`RecorderHandle::series` sends `RecMsg::Series`, the answer comes on a oneshot): a node's,
Zeal's (`zeal`) or the computer's (`machine`), from the 6 h ring for 1 and 6 hours, the
1-minute tier for 1 and 7 days and the 10-minute tier for 30 days and all, built by
`history::series_from_rows`, for the `get_series` command. Peer history comes the same way
(`RecorderHandle::peer_history` sends `RecMsg::PeerHistory`): each node's `ab` and `pc` in at
most 60 columns, for the `get_peer_history` command. So do comparisons over the block range a
list of nodes all synced (`RecorderHandle::compare` sends `RecMsg::Compare`), for the
`compare_nodes` command. `Zeal::recorder` keeps its
handle. The Dashboard's charts and sparklines read it (below).

**Dashboard.** The Dashboard's charts and sparklines draw the stored history.
`ui/src/series.rs` keeps what `get_series` gave for the shown node and the computer: CPU,
memory, read and write rates, height, blocks behind and peers (the count; the directions
come only from the peer lists). The page asks for them at once and every 30 s while it is
on screen in a shown window, each time with `since` from where the last answers reached,
and takes the answers of all kinds together, one ask at a time. Answers that land after the
series started over, for another node or span or for the same one picked again (the series'
version moved), are dropped: they follow points the series no longer has. Delete node data
starts them over too (`NodeState.chain_forgotten`), on a page on screen when it ends: the
backend forgot the node's series, and an answer that follows a `since` with no points changes
none. A node or range
picked, or the page shown again, while an ask is out is asked for as soon as that ask
lands, not 30 s later; the interval's own asks do not queue behind it. A range reads a span: 15 min and 1 h the
last hour, 4 h the last 6 hours, each cut to the range back from the newest row, and All
all of the stored history. The Height and Peers tiles' deltas come from it over every
range, as their sparklines do, and so does the Blocks per minute, so they reach past a start
of Zeal or of the page; over All they say since when they count (`since 23 Oct, 21:13`). A
node's heights are only those of its network since it last changed, as the backend serves
them (docs/RESOURCES.md, "Chart series"). The points' times are the backend's,
so a chart is built again only when an answer brings new points (the series' version) or
the range changes, never on the page's 1 s clock: a chart's data holds NaN at its
gaps, and a memo compared by value would tell its readers it changed every time it ran.
Besides, the UI keeps four histories since the launcher opened, in its memory.
`ui/src/stats_history.rs` holds every published `NodeStats` as a `Sample` (up to 4 h of the
monitor's 10 s tips; a sample of another chain, from a node moved to another network,
starts them again) and the peer lists' inbound and outbound counts by the time each list
was asked for (up to 4 h of the Dashboard's asks every 60 s; a time reads the counts of the
newest list at most 120 s before it). It answers, over a window, the block rate, the ETA to
the tip (at the rate the blocks left shrink: zebrad's estimate of the tip rises with the clock,
so a node slower than the network's own blocks is "not catching up", with no ETA; the samples
before genesis, with an estimate of 0, are left out), the last height change and how long the
peer count has been low, and whether the
lists of the current run cover the last 15 minutes without an inbound peer: lists at most
120 s apart from one at or before that time up to now, none with an inbound peer (two lists
far apart, from two visits to the Dashboard, cover nothing between them). `ui/src/metrics_history.rs` holds every
`MetricsSnapshot` reduced to the families the page reads (`KEPT_FAMILIES` in
`launcher_types::metrics`: disk and memory bytes, the network byte counters, ready and unready peers, downloads in
flight, the checkpoint height and so on; 4 h of 30 s snapshots), the newest one included.
`ui/src/resource_history.rs` holds the samples of the node's process tree
(the newest 180 of 5 s samples, 15 minutes, the newest minute with their process lists;
counted, not aged out, so a stopped node keeps its last run's) and answers the one-minute
rates of CPU and disk I/O, each process's rates and the last run's summary. No rate is taken
over more than 15 s of a run without samples, such as a hidden page's.
`ui/src/machine_history.rs` holds the computer's samples (4 h of 5 s samples) and answers its
CPU busy over a span and the episodes of the disk and memory verdicts, which it carries past
the samples it lets go. The tiles read them over the range the user picks up to 4 h (the
Mempool sparkline and the Mempool and Disk deltas over All too). A figure from them whose
samples start after the range does, as in the hours after Zeal or the page starts, says
since when (`Range::since`: more than a minute late), not `in the last 4 h`; the sync hero's rate and ETA use a fixed 15 min window (`HERO_RATE_WINDOW`),
so they do not move with the range control.
The four histories keep their samples in the order of their dates, which their windows
search by, and a sample dated before the newest one kept means the wall clock stepped back
(an NTP step, a dual-boot computer whose clock keeps local time). Every sample kept was then
taken before the new one, however it is dated, and how long before is not known: the
statistics, metrics and computer histories start again from the new sample, so no rate,
delta or episode spans the step, as in the stored history, whose first row after a step
starts with a gap. The peer lists, which the Dashboard asks for one at a time, start again
from a list asked for before the newest. The computer's history first lets its samples go
into the episodes it carries, which take a reading dated before the one before it for a gap,
as they take a sleep; a volume reading only when it is a read interval (60 s) or more
before, since a volume that holds several nodes' folders falls back to another folder's
slightly older read when a folder leaves the list or its read fails. The resource history
drops only the samples dated after the new one: its rates take no interval, and its memory
mean no sample, from more than their span of the run's own clock before the newest sample,
so a minute after a step is still one minute.

**Health verdict.** `ui/src/health.rs` folds the status, the latest statistics, both
histories, the log analysis and the updater state (`HealthInput`) into one `Verdict`: a
level (healthy, neutral, attention, urgent, problem), the rule that fired, a headline, a
reason sentence and the actions that fix it (Start, Stop it and start, Start now, Restart,
Show in logs with a filter, Edit the configuration, Open Settings (a port in use, and the end of
support of a release or a picked file, which a Zeal update does not replace), Reset the
configuration, Check for updates, Install, Cancel, Open data folder, and the recovery actions
of a failed launcher update).
The 21 rules are tried in order and the first match wins, cause before symptom: a failed
launcher update (1: on every node when the update did not complete, and only on a node
that did not come back until it runs with RPC and its channel's zebrad); every phase but
running (2 to 6: failed, backoff or crash loop, stopping, stopped or an earlier zebrad
still running, starting or a slow start, a start that downloads its release counting as
starting while its phase is still stopped or failed); what can be wrong while running: the disk with
the node's data almost full (19) and the computer's memory nearly exhausted (20, on the
node that carries the memory verdict), before 7 to 16 (a silent RPC, no peers, a stalled
sync, no new block at the tip, an urgent end of support or an install countdown, few
peers, a slow sync, recent errors in the log, a restart after a crash) and, between 15 and
16, the disk space low (19) and the memory low (20), which cause none of 7 to 14, and a
syncing Mainnet zebrad whose chain may not fit its disk (21),
then the end-of-support warning (16); then syncing (17) and healthy at the tip (18). The resource rules (`ui/src/health/resources.rs`, docs/RESOURCES.md) each have
a sustain time and a leave margin (`machine_history::Episode`), and rules 2, 3 and 15 add a
sentence when the memory or the disk had run short in the minute before an exit. Rule 0, `Verdict::connecting`, stands in before the first status. The thresholds
are the named constants at the top of the file (`STALE_AFTER` 45 s: three tips missed and 15 s to spare, `RPC_FIRST_ANSWER`
60 s, `RPC_SILENT_PROBLEM` and `SLOW_START` 5 min, `NO_PEERS_FOR` 2 min, `FEW_PEERS` 3 for
`FEW_PEERS_FOR` 5 min, `STALL_ATTENTION` 2 min and `STALL_PROBLEM` 10 min behind the tip,
`STALL_AT_TIP` 10 min, `RECENT_ERRORS` 10 min, `RECENT_CRASH` 1 h, `CRASH_LOOP` 3,
`EOS_URGENT` 3 days). `NodeState.phase_since` records when the node's phase last changed,
for every node whether selected or not, for the "stop requested N s ago" and "for N min" in
the reason. A running node's wait for its first statistics (rules 7 and 17) counts from it
too, not from the spawn: Running is the RPC's first answer, and a slow start is rule 6's.
zebrad's own stall line ("chain updates have stalled") makes rule 9 a problem and fires
rule 10 at once, until the height rises after it: zebrad writes a progress line once a
minute, so an older one says nothing about the silence since the last block.
After a sleep (`HealthInput.woke_at`), rule 7's silence and the stall times of rules 9 and 10
count from the wake at the earliest, as the herd's timers do: nobody polled the node across
it, the statistics stay from before it until the monitor's next poll, and zebrad's tip
estimate runs on while the height waits for its first block. A stall line of zebrad's whose
silence began before the wake says nothing either: zebrad times it on the wall clock too.
The sidebar's, the overview's and the node header's "RPC not answering", and the Dashboard's
freshness sentence ("No RPC answer for N min"), count from the wake the same way.
`summary_text` builds the plain-text report
that "Copy summary" puts on the clipboard (verdict, versions, phase, sync, peers, mempool,
disk, the node's resources and the computer's, ports, end of support, the newest problems and
the run's events, with absolute local times) from the same input, so it cannot disagree with
the page.

**Dashboard page.** `ui/src/pages/dashboard.rs` holds the signals the cards share, the
chart data and the page order; the cards are in `ui/src/pages/dashboard/`. `status_card.rs`
shows the verdict with its actions and the Copy summary button beside the sync hero
(figure, meter, rate, ETA, last block, and the checkpoint or full-validation line from the
metrics and the log). A node runs for days, so the times that are often from an earlier day
(full validation since, here, in the Chain card and in This run; the mempool's start in This
run; the process table's Started) give their day once it is over: `14:02` on the day itself,
`11 Dec, 14:02` after (`format::local_when_short`). `tiles.rs` holds the range row with its freshness sentence and the
six stat tiles with sparklines (Height, Blocks per minute, Peers, Mempool, Disk, Uptime)
from the stored history (the Height and Peers sparklines and deltas, and the Blocks per
minute from the heights; `count_change`), the statistics history, the metrics and the free space on
the node's data volume (Disk) and the status (Uptime); the Peers and Disk tiles take the
warning tone while the verdict's peer or disk rules hold. Before a node's first answer of the
session, the Disk tile's detail and the Peers card's caption wait for zebrad's metrics or RPC
only while it starts, runs or waits to restart (`Phase::is_active`); a stopping, stopped or
failed node's say its phase, as the sync hero does (`charts::idle_note`). The page itself
mounts the two inline SVG line charts (`ui/src/charts.rs`, no chart library; hover
crosshair, keyboard navigation and a table view) of the stored history: "Blocks behind the
tip", whose table adds the height and the estimated tip, and "Peers", the count, whose table
adds the Outbound and Inbound counts where a peer list reaches (a dash elsewhere: lists come
only while the page is shown) and the peer set's ready and unready counts from the metrics. A
chart's `Unit` (counts, the default; cores; memory in binary units with ticks on whole GiB;
bytes per second) writes its axis, end label, tooltip, table and summary, and a non-finite
value is a gap in its line. The x axis has at most four times on a clean step, from 15 s up to
52 weeks for the All range's two years of stored history (`charts::time_ticks`); on a chart
across a midnight a tick on a midnight reads as its date (`15 Dec`), or over more than a year
as its month and year (`Oct 2025`), and the tooltip, the table and the summary date a sample
from an earlier day than today (`9 Dec, 03:10:00`, `charts::sample_time`). A chart's x values
are numbers (`ChartData.xs`), Unix seconds or, by its `XKind`, block heights: a chart by height
has whole heights on its axis, at most four on a 1, 2 or 5 step, or five where four would leave
one and no scale (`charts::height_ticks`), and writes every height with thousands separators
(`3,651,200`). `resources.rs` is
the Resources card under the charts (see
[RESOURCES.md](RESOURCES.md)): four tiles (CPU, Memory, Disk or I/O, Processes) with rates
over the last minute and sparklines and three charts of the stored history on the range
control (CPU and memory beside the computer's, and disk I/O read and written), the table of
the node's processes in tree order,
and a line about the computer's CPUs (busy over the last minute), memory and swap (commit on
Windows, memory pressure on macOS). It stays
hidden until the node's first sample, a stopped node shows its last run instead of live
values, and a running node whose sampling stopped after a reader panic says it is not measured until
the next run; only its Memory tile takes a tone, the warning while the verdict's memory rule
holds. `activity.rs` is the activity row: Recent problems and This run (views from
`ui/src/components/log_insights.rs`) and the Peers card with its caption, the table of
connected peers and the handshake and obsolete-peer counters from the metrics. The table and
the caption's split by direction read `NodeState.peers`, the node's newest peer list: the
page asks for it with `get_node_peers`, which PeerWatch answers from its latest list, at
once and every 60 s (`PEERS_INTERVAL`) while it is
the shown tab, the window is visible (`AppState.shown`, from `visibilitychange` and
`window_shown`) and the node
is `Running` and has answered in this run (it has statistics), one ask at a time per node
(a node selected again while its ask is out gets no second one), each list filed as of the
time it was asked for. A list that lands once the node no longer runs is
dropped, and a node that stops loses its list. A failed ask keeps the last list, and the
first failure of each node's streak shows in the error banner. The node keeps where its asks
stand (`NodeState.peer_ask`), not the page, so a visit while its ask is out sends no second
one and a streak's banner shows once, however often the page is left. The caption says the P2P port is not
reachable only at the tip and when the lists of the run cover the last 15 minutes without
an inbound peer. `details.rs` holds the Node and Chain cards, each with Copy, from the status, the
statistics, the details, the settings, the metrics and the log facts. A stopped node's Chain
card keeps its last details, muted: the node keeps them (`NodeState.last_details`), so they
outlive the page, which is mounted only while it is shown. Delete node data forgets them,
with the statistics and metrics histories whose newest values the hero and tiles show
(`NodeState::forget_chain`), and starts the page's series over (above), so the page shows no
figure of the deleted chain, whether it is on screen when the deletion ends or shown after.
Every other slot renders in every state: loading, running, stopped and refetching replace values in place.

**Peers page.** `ui/src/pages/peers.rs` compares the Running nodes on the selected node's
network, the first 8 in node order, as `get_peers` reports them ([PEERS.md](PEERS.md)). Each
node has a chip, on by default; the rest are greyed ("8 at most"), and a chip whose node's poll
fails has a warning mark with the failure's kind. A chip change narrows the report's masks to the
chosen nodes in the UI (`project`) and asks nothing. A toggle picks the connected peers or the
address books. Address book is refused, with a tooltip, once a book report found that no chosen
node's run has `getnodeaddresses`, and never while every chip is off. A book's state row (All,
live, stale, connecting, never connected, failed, and unknown while an entry has a state Zeal
does not know) picks its entries,
and the range control (4 h by default) the history. The page asks for the report and the history
(`get_peer_history`) at once and every 60 s (`PEERS_EVERY`) while it is the shown tab in a
visible window and a node runs, and again when the Running nodes change. A change of set or
state asks for the report alone, a range change for the history alone, and a chip for neither.
The page keeps a report with the set and state it answered, and the cards label it by those,
so a failed ask after a change does not relabel the report held. While a book is `Waiting`
with no failure (a failed fetch is not tried again for 5 minutes) it asks again every 5 s, 6
times at most for one query. Under the
controls, one line per node says where its set comes from and how old it is, or why there is
none: waiting for its first list, or the failure that left it without one. "Reading peers:
asked once a minute." shows until a node has a list or a failure. The first ask for the
history reads every column of the range; each later one passes `since`, the time of the newest
row the page holds, and the answer's columns replace the page's from the column holding it.
Only a history read whole for the same range and nodes is followed this way, and an answer whose
column `width` or nodes differ from the page's (All's width grows with the history) makes the
page read all of it again. The cards live in `peers/`: `makeup.rs` draws the tick's `peers`
gauges as a 0 to 5,000 bar (live solid, stale light, pending outline, new dots, failed hatch)
and the rows' `ab` as columns on one y scale; `churn.rs` draws the `pc` differences, headed by
`NodePeers::connected`. Both build
each node's chart once from one memo of the history, say "Collecting: one point a minute."
below 2 columns, outline a column with no value (so their empty text stands only when every
column is known and zero, `Columns::blank`), and name a column by its time, or under All
by its day and time. `overlap.rs` heads each column with the node's set size and source,
draws each pattern's bar as a share of the largest row's, and for connected peers captions a
Zakura node's v2 count (`PeerGauges::v2`). `diversity.rs` lists a node only
when it has a set in the view (a gossiped one under All only, marked "gossiped set"), says
what Zeal left out of its list (`dropped N`, "listed more than Zeal keeps"), labels groups by
prefix, or by rank without one, and shows an agent's first 64 characters. `map.rs`, the first
card, asks for every report with `map` and draws its counts and the crawl's reachable nodes
([MAP.md](MAP.md)): their cells gathered with the chips' mask as `project` narrows
one, one `<path>` of arcs per layer over the land path, the dot nearest the pointer within
10 px found in Rust, and the GeoIP job's state with its button, which sends `geoip`; while the
job downloads or builds, the page asks for the report every 5 s. While Block origins is on it
asks `get_origins` every 10 s with `since`, keeps at most 1,000 blocks, draws those of the
page's range as a hatched layer, and keys the newest block's pulse and ring by its time (a
`<For>`), so a new block gets new elements and the CSS animation runs once; under reduced motion,
or for a block first announced over a minute before by the wall clock, it draws the ring alone. `blocks.rs` lists the last 10 with the captions; a tag is a text child,
never inner HTML.

**Log analysis.** `ui/src/insights.rs` folds every log batch, in `seq` order, into a
summary of the run: the sync stage from zebrad's `sync::progress` lines (syncing, near
the tip, at the tip, slow, stalled, waiting for genesis), deduplicated warnings, errors
and stderr lines with counts, lines per minute by level over the last hour, and the
startup milestones of the current run (state opened, peers, RPC, first progress report)
with the peer, checkpoint and mempool facts. The log is streamed only while the node's
page is shown, so two things do not rest on its lines alone. A minute whose lines never
reached the analysis (a replay or a batch that starts past the line after the last one it
took in, or a gap marker: the ring let them go before the log was streamed again) is
unknown, not quiet: the activity chart draws it as a dashed outline whose tooltip says it
was not received, and its table row has dashes. And the runs follow the status too: each
spawn the status shows (`Status.started_at`) starts a run, its facts afresh, even when its
first lines never came (`Insights::run_spawned`); zebrad's first line of a run, when it
comes, belongs to the run the status started for it, and while that line has not come,
the lines from before the run's spawn, which a replay brings, tell nothing of it (an earlier
run's start line among them counts as an earlier run). The Logs page shows these cards in a
collapsible analysis panel, with the stage card and the activity chart; the dashboard
shows the recent problems and This run; picking a problem filters the Logs page to it. The
list's lines show their time in the browser's zone, as these cards do (`log_view::log_time`);
the hover title keeps the line's UTC timestamp. The
Logs tab and the node's sidebar item carry a count of the problems that came since the node's
Logs page was last looked at (`NodeState::unseen_problems`): the growth of `problems_total` in
the backend's `LogCounts`, which the ticks bring, since the counts taken when the page was
looked at ("N warnings or errors since you looked"). The backend counts every line it records,
so lines the stream left out (a gap marker, a replay past what the ring kept) keep their
problems on the badge; the badge moves with the ticks. That total counts the WARN and ERROR lines of every run
and a new run carries it on, so a run that ended since the look keeps its problems on the badge,
even when its last counts never arrived (ticks coalesce, and none go out while the window is
hidden); counts that went back, from a new supervisor, are all unseen.

**Run events.** This run lists the newest events of the current run, newest first, from two
sources (`Insights::events`, `ui/src/insights/events.rs`). The log gives the run's
milestones (those within 2 s of each other on one row), the first appearance of each ERROR
and stderr problem, one line per earlier run, and the launcher's own notes since the
previous run stopped: `launcher_event` reads the supervisor's `zebrad started (pid N)`,
`stop requested`, `zebrad exited (...)`, `restarting zebrad in` and `not restarting zebrad`
lines and its reports of a stale zebrad terminated or a start, stop or kill that failed,
a Zakura node's naming `zakurad`. The texts about a node's runs (its verdict, its exit, its
timeline, its run's header) are written for zebrad and name a Zakura node's program and file
through `format::named`, with the node's `kind`. So do these Dashboard texts: the Node card's
hard-stop row, the Chain card's empty state, the Peers caption, the Disk tile's detail, the
Blocks behind subtitle, This run's empty state and the Grafana line; and on the Logs page the
Sync stage card, the startup timeline's empty state and the log list's empty state; and the
verdict actions' failures ("Could not start zakurad: …", `status_card::action_verb`). The Node
card's version row and the stale banner's text (`stale_banner::stale_text`, whose binary path
`named` must not touch) name the program with `kind.program()`.
The session gives what the UI observed itself, recorded with
`Insights::record_session_event`: status transitions (a new phase, a new last exit, a stale
zebrad found; `status_events`), the updater's steps (`update_events`) and the configuration
changes (`config_outcome_event`, `config_replaced_event`). `merge_events` puts both in one
list: a session event that repeats a logged one of the same kind within `DEDUPE_WINDOW`
(120 s; problems must also match in text) is dropped, except for exits and restarts, where
the session's copy carries the backend's exit time and crash count and the log's copy goes
instead.

**Mock states.** Outside Tauri (`trunk serve`), `ui/src/mock.rs` stands in for the backend
and the page URL's query picks the state it starts in; the table at the top of that file
lists every flag, and [ui/README.md](../ui/README.md#develop-in-a-browser-mock-mode)
describes the states. The dashboard's verdicts come from `?running` (zebrad is already
running when the page loads), `?stalled` (the height stops while the tip estimate creeps
on: "Sync stalled"), `?nopeers` (0 peers everywhere and an empty peer list: "No peers" once
two minutes of samples agree), `?rpcfail` (Zeal cannot read the RPC cookie: no statistics,
the strip's "RPC error" and "Waiting for zebrad's RPC · cannot read the RPC cookie", then "RPC
not answering" after a minute), `?crashloop` (zebrad panics about 15 s after every start and
is restarted after 5, 10 and 20 s: "zebrad crashed", then "Crash loop", with the exits and
restarts on This run), `?eos=soon` and `?eos=halt` (the end-of-support warning and halt),
`?stale` (an earlier zebrad still running), and `?update=countdown` and `?update=health`
(the install countdown and a launcher update that did not come back healthy). The mock samples
its main zebrad's resources every 5 s while it has a pid; `?os=macos` and `?os=windows` give the
Resources card those platforms' figures and labels, and `?backfill` starts its run 45 minutes
before the page loaded, with the samples of the 40 minutes before the load, so the card's
charts have history at once. The computer's samples list the volumes of the nodes' data
folders, and the resource rules come from `?lowdisk` (1.4 GB free on the main node's
volume: "Disk almost full"; `=low`, 12 GB: "Disk space low"), `?lowmem` (4 % of the memory
available, with `?backfill`: "Memory nearly exhausted"; with `?crashloop` zebrad is killed by
signal 9; `=low`, 8 %: "Memory low"; `=commit`, Windows' commit charge at 96 %; `=restart`,
an 8 GiB computer, so Restart is offered) and `?nofit` (40 GB free beside the state while
syncing Mainnet: "The chain may not fit"). `?attip` and `?tip=<h>` put zebrad at the tip. The herd's
agreement comes from `?herd&agree` and `&agree=behind|stall|fork|race|split|impl|channels|
restart|deepfork|silent|herdstall|replaced|pair|otherchain` (see [The herd](#the-herd)).

**Appearance.** `Settings.theme` (`system`, `light`, `dark`) is resolved against the
system preference in `ui/src/theme.rs` and applied as `data-theme` on `<html>`; every
colour in the stylesheets is a token, and the embedded Grafana follows the same theme.

On Mainnet, zebrad halts a number of days after its estimated release height that each
release sets (`EOS_PANIC_AFTER` in Zebra's `end_of_support.rs`: 56 days for 7.0.0, 7 for
7.3.0, 32 for 8.0.0), and warns before that, so an install that never updates stops working.
The UI shows an EOS countdown, a warning banner, and a blocking halt card with no restart
loop.

## The herd

The nodes Zeal runs check each other ([HERD.md](HERD.md); its agreement core is built). For each
network, from every witness node's best block, Zeal says in one sentence whether the nodes are
on one chain, and which are behind, stuck or on another branch.

```text
registry ── members_of ── watch<Vec<MemberInput>> ──▶ agreement[Mainnet], agreement[Testnet]
each node ── status, stats (best), spec ── a tip or phase changed ──▶ │ Engine (launcher-herd)
                                                                      │ getblockhash probes: RpcTipSource,
                                                                      │ Semaphore(2) and 3 s each per node
                                          watch<HerdView> per network ◀┘
                                                 ├──▶ event `herd` (at most 1/s per network)
                                                 └──▶ command `get_herd`
```

- **The engine** (`crates/launcher-herd/src/herd/`) is sans-IO: `Engine::begin` takes each
  node's facts (kind, program, phase, statistics) and the time (`Now`: a monotonic clock for
  durations, the wall clock for the statistics' age and wake detection) and returns probes;
  `answer` takes their results and returns follow-ups; `finish` classifies. Placement
  (`search::place`) puts each distinct tip, highest first, on the branch whose top node has
  its hash at its height, or on a branch of its own; the fork search (`search::fork_search`)
  walks three heights down, gallops by 4, 8, 16 and so on to 1,000 blocks below, then bisects,
  trying the pair's last fork first, and reports a split past zebrad's rollback window as
  deep. A node's relation is excluded (stopped, starting, restarting, stopping, halted, no
  statistics), catching up (syncing, or in its probation of 2 minutes, 10 s for
  one already at the tip), in agreement (within 2 blocks), racing, lagging, stalled, forked
  or unknown (probes failed twice; it is set aside for 30 s so it holds up no one), with a
  10 s debounce across two rounds. The herd is off (fewer than two nodes, or fewer than
  two running nodes, when the actor runs no rounds at all), checking,
  single, agreed, degraded, split or stalled, with a level and one sentence
  (`verdict::headline`). The time rules follow the target spacing at the top (75 s before
  NU7, 25 s from it, from zebrad 8.0.0's activation heights in `herd/upgrades.rs`),
  measured as S_eff between S and 3 S once 30 blocks arrived; Testnet races up to 6 blocks
  and stalls only at attention.
  zebrad on every channel and Zakura are witnesses, so every node counts and the code has no
  vote (HERD.md's other votes name kinds Zeal does not run); a split that lines up with families
  (zebrad's channels count as families) reads as implementations that disagree. A round asks
  at most 64 probes; answers more than 1,000 blocks below a tip outlive it.
- **The actors** (`crates/launcher-core/src/herd/agreement.rs`), one per network, own their
  engine. A small task per node says when its tip, phase or spec changed. While two or more of
  the network's nodes are Running, a round runs then (changes within 250 ms make
  one) and every 10 s, and once more if the tips moved while it ran. With fewer, the actor
  runs one last round, unpublished, so the engine sees the node that left, publishes Off,
  drops its sources, and waits with no timer until a member or a phase changes; the engine
  keeps what it knew, and a spell Off longer than a minute restarts its timers as a sleep
  does. A node's facts carry its run's start time (`Status.started_at`), so a node that
  stopped or restarted with no round to see it goes through its probation again.
  Probes run on the node's own cookie-authenticated RPC (`tips::RpcTipSource`, over a clone of
  the client its monitor made for the run, `MemberInput.rpc`, rebuilt when the monitor makes
  a new one), at most two in flight per node, each within 3 s, and reach the engine
  as they arrive. The view is published on a `watch` when more than its time changed. A task
  beside each actor holds that `watch`'s sender and starts a new actor, with a fresh engine,
  when one panics, logging "herd checks restarted" and adding to Zeal's restart count
  (`HerdConfig::restarts`), which raises ZEAL ERROR.
- **The app** starts the actors over the registry (`herd::spawn`), forwards each network's
  watch as the `herd` event and answers `get_herd` (`src-tauri/src/bridge.rs`,
  `commands.rs`).
- **The UI** keeps each network's view (`AppState.herds`). For the network the window shows,
  the overview's header line says "agree on" the top or the herd's state in a few words, and
  when the herd asks for attention its sentence and a line per split (sides, tips, the last
  common block and both first divergent hashes, cut, and whole in its tooltip and Copy) open
  the problems strip; each counted node's row in the Performance page's Efficiency table says
  where it stands ("agrees"), the network's tab in the
  sidebar has a check while the nodes agree, a warning mark or a cross for a problem, and a
  node's sidebar item has its state in its title
  (`ui/src/herd_view.rs`, pure and tested natively). The sentence names the top block, so a
  screen reader hears it only when the herd's state or level changes (`announcement`), and
  the tab's accessible name carries the state without heights (`tab_state`); the tooltip has
  the sentence. A network without a herd shows nothing.
  The mock runs the same engine every 5 s over its nodes, with the scenarios of
  `ui/src/mock/agreement.rs`.

## Updater (opt-in)

Modes `Off`, `Notify`, `Auto` (`settings.update_mode`); Off until the first-run choice,
which preselects Notify.

- **Off** makes zero network requests: nothing is scheduled and no plugin `Updater` is
  built. Only an explicit "Check for updates" (`check_for_update`) reaches the network.
- **Notify** checks 30 s after launch, then every 6 h ± 10 % (seeded jitter), and shows
  what it found. Installing is always a user click. The time the computer sleeps counts:
  a check is due when either the monotonic clock (which stops during a suspend on Linux
  and macOS) or the wall clock says so, and the updater reads the wall clock at least
  once a minute while a check is scheduled.
- **Auto** also downloads a found update in the background. It installs only on a user
  click, or by itself when zebrad's end-of-support warning is on (the estimated halt is
  within 14 days, the earliest of the running Mainnet zebrad nodes', or a node's zebrad
  already refused to run), and then only after a visible 60 s countdown that
  `cancel_update` stops. Never silently mid-session.
- The `.deb` cannot update itself (root, package manager): it is Notify-only and the UI
  links to the releases page (`UpdateInfo.can_install = false`). Development builds
  cannot install either; on macOS only a release build running from inside a `.app`
  bundle can (`bundle_type()` reports `App` for every macOS build). Neither can an
  AppImage or a `.app` whose folder cannot be written (`updates::install_folder_writable`,
  asked once at launch): an app run from its disk image or from the read-only copy macOS
  makes of a quarantined app, or an AppImage in a folder such as `/opt`. A folder only an
  administrator may write still does on macOS, where the installer asks for the password.
  Offering Install there would stop every node for an install that fails.
- A check times out after 30 s; a download after 1 h (the plugin copies the check's
  timeout into the `Update`, so the backend replaces it before downloading). A download
  can be cancelled sooner.

### Updater actor

The policy and the flow are Tauri-free, in `launcher-core::updates`: pure policy
functions (schedule, auto-install rule, stale-check warning) and an actor that applies
them. `src-tauri/src/updater.rs` implements the actor's `UpdateBackend` with
`tauri-plugin-updater` and forwards its state to the UI.

```text
  commands ──mpsc<Cmd>──▶ updater actor ──▶ watch<UpdateInfo> ──▶ events update_info,
  watch<Settings> ──────▶     │  ▲                                  update_state
  watch<NodeStats> (EOS) ─▶   │  │ results (job id)
  watch<Status> ────────▶     ▼  │
                         child tasks: check | download | install
                                    │
                    UpdateBackend (tauri-plugin-updater)   NodeControl (supervisor)
```

States (`UpdateState`, tagged `state`):

```text
Idle ──check──▶ Checking ──▶ UpToDate | Error | Available
Available ──install (or Auto)──▶ Downloading ──done──▶ ReadyToInstall{countdown: None}
ReadyToInstall ──Auto + EOS warning──▶ ReadyToInstall{countdown: Some(60..1)} ──0──▶ Installing
ReadyToInstall ──install──▶ Installing ──▶ (launcher restarts)
cancel: Checking → the found update or the state before the check (UpToDate, Error, Idle),
        Downloading → Available, countdown → ReadyToInstall{None}
update_mode → Off: abort everything except an install in progress → Idle
```

Install sequence, in a child task. "zebrad" is every node: the updater's `NodeControl` is
the herd (`src-tauri/src/updater.rs`), whose stop stops every node that runs, side by side,
and whose start starts those again.

```text
Update::verify (minisign, signed version; spawn_blocking)  -- fails: Error, zebrad untouched
  -> note the nodes that run or will without the user (RegistryHandle::running_nodes: active,
     or stopping on the way to a start, as in a restart or a config apply)
  -> stop every node (graceful, kill after its grace period), capped at the longest
     supervisor::shutdown_cap = max(grace + 10 s, 70 s), the exit flow's cap; from the
     stop until the install failed, every node's start is refused (the herd holds each
     node's NodeGates::block_starts), so no Start in the tray or the UI runs a node
     the installer must replace
  -> NodeControl::before_install, outside that cap: the history recorder closes the runs that
     stopped and writes and syncs its files (RecorderHandle::checkpoint, at most 10 s), which
     the Windows installer's exit skips
  -> write <config>/pending_update_check {from, to, running_nodes}
  -> Update::install -> exit::restart: the exit flow, then Tauri's restart
     (Windows: the installer exits the app)
stop fails -> start the nodes again that ran, Error
stop exceeds the cap -> keep waiting for it (up to the cap again), then start the nodes
                        again that ran (never on top of a stop in flight), Error
install fails -> remove the marker, let starts again, start the nodes again that ran, Error
(Error once the nodes run again, or after the cap while they are still starting)
Zeal quits before the install began -> no install and no marker; the quit stops the nodes
Zeal quits during the install -> the quit waits for it (up to 120 s; 5 s for Cmd+Q on
                                 macOS), then exits instead of restarting; the next launch
                                 runs the new version
```

The launcher verifies the package once, right before stopping zebrad; the plugin also
verifies inside `download` and `install`. The marker is written only after zebrad
stopped, so a crash or failed stop before the install leaves no marker behind.

At the next launch, if `pending_update_check` exists, the health gate checks the launcher
version: the newly installed launcher version, or a newer one the user installed since,
must be running. Every node the marker lists as running (`PendingUpdate::running_nodes`;
a node removed since is left out) that runs a bundled channel's zebrad must also reach
`Running` with an RPC address within 5 minutes, each checked side by side and started first
unless it starts at launch by itself. A listed node that runs a downloaded release (every
Zakura node) or a picked file is not checked: it is only started again, unless it starts
at launch by itself (`gate_nodes` in `src-tauri/src/updater.rs`). A node that had halted
at its end of support is not in the list. The 5 minutes
count only the time the computer is awake: the gate counts them in steps of at most 10 s,
and a step of a minute or more spans a sleep, which the monotonic clock counts on Windows,
so it counts nothing.

Once a node's RPC stats carry a zebrad version, the gate checks it with that node's own
`ZebradChannel::version_matches`. Stats wait for zebrad's first `getinfo` that answers, so a failed one
delays them to the next `getinfo` (a minute later) within the 5 minutes, and a node that
reports no version by then fails as not healthy. The base version must
equal the channel pin.
Build metadata does not relax that check: when it reports a commit hash, such as
`7.1.0-alpha.0+git.<commit>`, the hash must also match the pinned commit. A base-version
or reported-commit mismatch fails the gate promptly instead of waiting for the 5-minute
timeout. The marker is removed once the gate has its result, pass or fail, so a failure
is reported once and not checked again at the next launch. On
failure the `update_health_failed` event (and `UpdateInfo.health_failure`) carries a
message, led by the node's name when several were checked, the node's id (`node`, `None`
when the update did not complete), and recovery hints:

| Outcome | Recovery |
|---|---|
| still the old launcher version: the update did not complete | open logs, releases page |
| a running node's RPC stats report another base version than its channel pin | reinstall the intended bundle, open logs, releases page |
| zebrad `Failed { EosHalt }`: past its end of support, update required | releases page |
| zebrad failed otherwise, stopped by itself (exit code 0 with no stop asked for, which is not restarted), or not `Running` with RPC (and a reported version) in 5 minutes | open logs, reset config, releases page |
| a stale zebrad (`Status.stale`) still blocks the start at the limit, or blocked it and exited while the node stayed stopped; names its pid and binary | open logs |

A stale zebrad from an earlier launcher run is not an update failure: the gate's start
(and the restart after a failed install) shows it in `Status.stale` like the start at launch,
the gate waits for the user to resolve it, and the 5 minutes start again once a start goes
ahead. One that exits by itself (or is ended outside Zeal) leaves the node stopped: nothing
starts it again, so the gate keeps its time limit and then says the node was not started.
Nor is a node the user stops during the check and leaves stopped until the 5 minutes are
up, or stops and removes. A restart (Restart, or a saved configuration) passes through
that stop, so a node started again is still checked within the same 5 minutes.
When the update did not complete, the nodes that ran are still started again unless they
start at launch.

`UpdateInfo.stale_check_warning` is set when the end of support is within 28 days (or
zebrad halted) and no check succeeded in the last 14 days; the last successful check
is kept in `<config>/updater.json`.

- Endpoint: `https://github.com/ZcashFoundation/zebra-launcher/releases/latest/download/latest.json`,
  the latest non-prerelease release, from `plugins.updater.endpoints`. Release
  candidates are rehearsed with a build-time endpoint override (`TAURI_CONFIG` or
  `--config`, see [RELEASING.md](RELEASING.md#update-rehearsal)), never a runtime
  environment variable; only debug builds read `LAUNCHER_UPDATE_ENDPOINT`.
- `allowDowngrades = false` and `requireSignedVersion = true`; roll forward only. What
  `verify` checks is in [SECURITY.md](SECURITY.md#what-the-updater-verifies).
- Updatable formats: AppImage, NSIS per-user, `.app.tar.gz` per macOS arch. The plugin's
  `zip` feature is off, so zipped NSIS and gzipped AppImage updates are refused.

## Release pipeline

```text
Stable ZEBRAD_VERSION/ZEBRAD_COMMIT     Beta ZEBRAD_BETA_*     Nightly ZEBRAD_NIGHTLY_*
  | Stable and beta Linux: verified Zebra release tarballs; their other targets:
  | build the pinned tag. Nightly: build the exact pinned commit on every target.
  |- zebrad-sidecars.yml channel=stable  -> sidecars
  |- zebrad-sidecars.yml channel=beta    -> sidecars-beta
  '- zebrad-sidecars.yml channel=nightly -> sidecars-nightly (Linux: Ubuntu 22.04)
       every target: version/commit and generate checks, provenance attestation
       every Linux sidecar: glibc-floor check
all three -> zebrad-docs.yml -> zebra-docs artifact (Book, Config, Changes at exact pins)

tag v* -> release.yml
  1. create one draft release; pass its id to the matrix
  2. unprivileged jobs, no secrets: three sidecar matrices, docs, cargo tauri build --no-bundle
  3. environment "release" (required reviewer, no caches): cargo tauri bundle,
     codesign + notarization (macOS), Azure Artifact Signing (Windows app and sidecars),
     updater .sig files
  4. final job: latest.json with all five platform keys, SHA256SUMS,
     keyless cosign bundle, attestations
  5. a human smoke-tests all channels and offline docs, then publishes;
     publishing makes latest.json live
```

Targets: macOS Apple Silicon, macOS Intel, Windows x64, Linux x64 and arm64. Linux ships
AppImage and deb, built in `ubuntu:22.04` containers (glibc floor 2.35, above zebrad's
2.34). See [RELEASING.md](RELEASING.md) and [SECURITY.md](SECURITY.md).

CI ([`.github/workflows/ci.yml`](../.github/workflows/ci.yml)) runs, on Linux,
`scripts/check-versions.sh`, fmt, clippy with the mutex ban, the tests, the UI crate's
clippy for `wasm32-unknown-unknown` and `trunk build --release`, `cargo deny`, and
shellcheck and actionlint over the scripts and workflows; clippy and tests on
`windows-2025` and `macos-15`; on pushes to `main` and on pull requests that change
the stable zebrad pin, the real-zebrad contract tests against the verified release binary.
`bundle.yml` builds bundles with all three real zebrad sidecars and their offline
documentation for all five targets, by `release.yml`'s compile, bundle and re-sign path
with a stand-in updater key, and checks the `latest.json` made from them.

## Footprint

Zeal measures its nodes, so its own cost must stay too small to skew theirs. It polls each
node's RPC in tiers and its metrics every 30 s, reads every node's process tree and its own
in one `/proc` scan every 5 s, sends the UI one `tick` of what changed every 5 s and nothing
while the window is hidden, streams the log of the one node the UI shows, and writes each
node's log file at most once a second ([Actors](#actors)).
`crates/launcher-core/tests/footprint.rs` measures the backend with four fake zebrads, the
window shown for half the time and hidden for the other half, and fails when a check that
depends only on that cadence is missed ([DEVELOPMENT.md](DEVELOPMENT.md#footprint)).
Measured on 2026-12-09 on a 32-CPU WSL2 host running about 120 processes, beside the same
harness run on the code before this work. Busy nodes log 20 lines a second each, quiet ones
one every 10 s:

| Cost | Before | Now | Target |
| --- | --- | --- | --- |
| Backend CPU, quiet nodes | 0.32 % of a core | 0.07 % | ≤0.3 %: met |
| Backend CPU, busy nodes | 0.93 % | 0.63 % (0.65 % shown, 0.60 % hidden) | ≤0.3 %: **missed** |
| Backend RSS, busy nodes | 28.6 MB | 13.6 MB, the launcher core alone: a test process without Tauri, GTK or the webview | ≤60 MB: not measured here |
| Requests to each node | 53.7 a minute | 11.0 with M4's `/ready` once a minute (10.0 before it, in M3); the node on screen 4 more while its Dashboard is shown (its peer list); the main branch's top node one `getblockhash` per syncing node every 5 minutes, for the herd (not in the harness, whose fakes share one tip); all counted on `NodeHandle.requests` | ≤16 syncing: met; ≤11 synced: met, but the node on screen, at 15, misses it while shown |
| `/proc` reads every 5 s | 4 scans, 2.9 ms | 1 scan, 1.5 ms | 1 scan |
| Events and replies to the UI while shown, log batches left out | 181.6 a minute, 0.59 MB | 11.4 ticks, 3.9 peer lists and 13.8 series replies a minute, 0.08 MB | 12 ticks a minute plus phase changes; ≤0.2 MB a minute |
| Anything to the UI while hidden | as when shown | nothing | nothing |
| Log lines to the UI, busy nodes | every node's, 4,694 a minute | the shown node's, 1,116 a minute | one node's |
| Log batcher wakeups with nothing to send, quiet nodes | 2,376 a minute | 0, by construction: the deadline is polled only while a batch waits | 0 |
| Write syscalls to the node log files, busy nodes | 4,695 a minute, one per line | 240 a minute, one a second per node | ≤1 a second per node |
| Write syscalls in all, quiet nodes | 384 a minute | 110 a minute | — |
| History files | none | 1.4 MB a day per series, 1.65 MB for the largest (rows of 136 to 161 B) | ≤1.8 MB a day per series: met |
| Storage the history dirties, quiet nodes | none | 16.4 KB a minute for six series, about 3.9 MB a day each (appends every 5 minutes) | — |

The busy nodes are the fakes of the workload the target is set for (a 50 ms heartbeat), and
there the backend takes twice the ≤0.3 % target. Hiding the window barely lowers it, and the
quiet run, whose nodes differ only in how much they log, takes 0.07 %: the cost is in each log
line's way through the backend, from the node's pipe to its ring and its file, about 65 µs a
line at 80 lines a second, not in what reaches the UI. The hour beside a real zebrad adds to
that load, so the target is likely missed there too.

Since PeerWatch, every Running node gets `getpeerinfo` once a minute, shown or not, and the
Dashboard's peer list reads PeerWatch instead of the node: the target is ≤17 a minute while a
node syncs and ≤12 once it is synced, for every node, the one on screen included (decision P1
of the peers design), and the footprint test checks 12. The figures above and below were
measured before it.

The Dashboard asked then for the node it shows: its peer list every 15 s (once a minute now,
from PeerWatch) and its stored history every 30 s. The peer list took that node from Zeal's 10 requests a minute to 14 while the
page is shown, above the ≤11 a synced node is allowed: the target's arithmetic counts only
the polls. M4's `/ready`, once a minute, makes it 11 a minute for every node not on screen,
syncing or synced (the ≤16 for a syncing node had allowed `/ready` every 10 s until its first
200), and 15 for the node on screen while shown; the footprint test checked both. A 180 s run
on 2026-12-11 measured 11.0 a minute to each of the three fakes not on screen (`/ready` 1.0)
and 13.0 to the node on screen. The busy nodes' log, at 20 lines a second, adds 0.36 MB a minute to the UI while
its page is shown. The fakes share one tip, so the herd's block hash probes of nodes at
different heights are not in these figures. The history's rows came out larger than the
170 B its target assumed ([RESOURCES.md](RESOURCES.md#what-the-monitoring-costs-zeal)).

Not measured here: the webview (no WebKitGTK on the host; its target is ≤1 % of a core on
the Overview and ≤0.1 % hidden), the backend over an hour beside a real zebrad, the share of
the backend's CPU and memory that Tauri, GTK, the tray and the updater take, which the test
process does not load (the ≤60 MB target is for Zeal's row of the real app, which on Linux
counts the WebKitGTK helpers too), and the scan on a host with thousands of processes.

## Decisions

Recorded by the maintainer on 2026-10-23:

- Tauri 2 stable, in this repo with its own CI; native installers that need neither Rust
  nor Node on the user's machine.
- Leptos CSR frontend: no SSR or server functions, no `tauri-sys`.
- Metrics: the RPC status strip first; a user-run Grafana in an iframe as the easy path,
  never bundled.
- Graceful stop through an upstream opt-in stdin-close mode in zebrad.
- Signing: Apple Developer ID with notarization; Windows through Azure Artifact Signing.
- Five targets, with separate per-arch macOS builds.
- A long-lived minisign updater key, documented as an exception to Zebra's ADR 0008
  (Tauri's updater has no keyless mode).
- Identifier `org.zfnd.zeal`; the launcher has its own semver; About shows
  "Zeal X.Y.Z (zebrad A.B.C)".
- AppImage and deb on Linux (deb is Notify-only); NSIS only on Windows.
- No mutexes in Rust code, enforced by [`clippy.toml`](../clippy.toml).
- No history rewrite; the browser demo is deleted.

For the three-channel work on 2026-11-03: bundle Stable, Beta and Nightly on every target
despite the installer growth, so channel selection and documentation are fully offline;
keep Stable as the default, offer Beta only while semver-newer, and warn with the pin
metadata on prereleases. A node's channel is immutable because newer Zebra databases
cannot safely be reopened by Stable (since M4, the node's Settings switches it with that warning). Package each exact commit's mdBook, default config
and changes as local resources in a sandboxed, themed asset iframe. Keep the existing
launcher-version update gate and add per-channel RPC zebrad-version checks. Beta and
Nightly have manual bump scripts, not a new automatic bumping bot.

Routine choices: minimal managed `zebrad.toml`; an app-owned state dir chosen at first
run, never reusing a CLI zebrad's state; `zcashd_compat` unsupported; a GitHub App token
for the existing Stable watcher PRs.
