# Zeal UI

The launcher's user interface: a [Leptos](https://leptos.dev) 0.8 app, client-side rendered only
(no SSR, no server functions), compiled to WebAssembly by [trunk](https://trunkrs.dev). There is no
Node, npm or pnpm anywhere in the build.

## Prerequisites

```sh
cargo install --locked trunk   # 0.22.x
```

The `wasm32-unknown-unknown` target comes from `rust-toolchain.toml`. trunk downloads the
`wasm-bindgen` CLI matching the `wasm-bindgen` version in `Cargo.lock` (`[tools] wasm_bindgen` in
`Trunk.toml` is deliberately unpinned; the crate and the CLI must match exactly) and `wasm-opt` for
release builds.

## Develop in a browser (mock mode)

```sh
cd ui
trunk serve        # http://localhost:1420, rebuilds and reloads on save
```

Outside Tauri there is no `window.__TAURI__`, so `api.rs` routes every command to `mock.rs`, a fake
backend that makes every page demoable. Its node-scoped API is the backend's (`mock/nodes.rs`):
every node command and event carries a node's id, and the mock's zebrad below is the first node.
Like the backend, the mock sends a status change at once and the other values (statistics,
details, metrics, resources, log counts, the computer's) in a tick every 5 s, so they show up to
5 s after they change; every node counts the lines it logs as the supervisor does, from 0 again
at each start, and keeps its newest 2,000 lines whether or not the page streams them, which a
subscription replays from its `since` and `log_history` reads; the page streams one node's log at a time, a new
subscription or `unsubscribe_logs` ending the last; a run's last sample goes in the tick that brings the run's end, as `ended`. Unlike the backend, it ignores `set_ui_visible`: its ticks go on while the page is
hidden.

- zebrad "starts" on load (Starting, then Running) and Start / Stop / Restart change the phase
  after short delays;
- the Logs page receives batches of real zebrad 7.0.0 lines (from
  `crates/launcher-core/tests/fixtures`), and now and then a `Launcher` line "7 lines dropped"
  stands in for skipped lines, as the Tauri bridge sends when the UI falls behind; those lines
  were never logged, so `log_history` cannot fill them, and the page shows the "… N lines
  dropped" marker;
- node stats tick while Running, with zebrad's own warning, which the Details show as
  "zebrad reports: …", and an end-of-support date 41 days away so the EOS banner
  shows; `?eos=soon` moves it to 10 days (the banner then offers "Check for updates"), and
  `?eos=halt` makes zebrad halt at its end of support (Failed, with the halt banner);
- The config editor (a node's Settings → Advanced): a config containing `bogus` is "rejected" and rolled back with zebrad's real error
  text; a config containing the line `# simulate-conflict` gets the "file changed on disk" error;
  one containing `# simulate-read-failure` makes the reload after Save fail (add `bogus` too to
  see a rollback followed by a failed reload); one containing `# simulate-port-taken` finds the
  RPC port taken before zebrad runs, so the file is put back, the draft kept, and the node shows
  "did not start". "Reset to managed defaults…" works once the node is
  stopped and replaces the text with the launcher's minimal file for the network and data folder in
  the settings. `?configfail` makes the first read of the config fail, as for an unreadable file; Reset stays available then;
- open `http://localhost:1420/?rpcfail` to see Zeal fail to read zebrad's RPC cookie: no
  statistics come, the status strip shows the RPC error with its count of failed calls, and
  the verdict reads "Waiting for zebrad's RPC · cannot read the RPC cookie", then "RPC not
  answering" after a minute;
- open `http://localhost:1420/?stale` to simulate a zebrad left behind by an earlier launcher run:
  the stale-process banner shows, the overview's card reads "An earlier zebrad is still
  running", the sidebar reads "blocked" (the full text is in its tooltip), and the card,
  sidebar and node header show a red status dot; the strip's Start fails with a "Last error",
  and "Stop it and start" clears them all: the strip shows a Start, Stop or Restart failure
  only until the node's next run, however that run was started;
- open `http://localhost:1420/?firstrun` for the first-run wizard, over an empty window: zebrad
  stays stopped until Finish; picking Zakura (alone or with Zebra) on "What to run" opens the
  add-node dialog for Zakura after Finish (docs/MULTI-NODE.md, "First run"); the default data folder has 212.4 GB free (so the low-space warning shows), "Choose
  another folder…" always picks `/mnt/storage/zebra` (1,834.5 GB free).
  Combine both flags (`?firstrun&stale`) to see Finish report that zebrad did not start.
  `?firstrun&storeddir` starts with a data folder chosen in an earlier, unfinished first run
  (`/media/small-disk/zebra`, 120.0 GB free, so the low-space warning shows; the free space is
  read with the read-only `free_space`, which answers after 1.5 s while Next stays enabled), and
  `?firstrun&running` has zebrad already running with Start failing, which Finish treats as
  success;
- Settings are kept in memory; set the Grafana URL on the Grafana page to see the iframe (it stays
  blank unless Grafana runs on that address). `?viewer` shows the pages as a website viewer sees
  them: Zeal settings as plain values, no save bars. `?declared` plays a zeal-headless whose
  headless.toml owns the nodes the page starts with and every setting it can set: those read
  as they are, tagged "set in headless.toml", with no Remove node or "Change…" (docs/WEB.md,
  "What headless.toml owns"). Without `?firstrun` the first run counts as done. "Change…" for the data
  folder and "Delete node data…" work once the node is stopped (they refuse with "stop zebrad
  first" otherwise, like the backend); the mock state is 248.3 GB. "Copy diagnostics" shows the
  text below the button when the browser denies clipboard access, as headless browsers do;
- launcher updates: the mock runs version 0.1.0 with updates Off, and "Check now" (Zeal settings) or
  "Check for updates" (dashboard) finds nothing. `?update=…` starts in a state, with the mode
  that goes with it, and a check then finds 0.2.0 (84 MB) unless noted:
  - `available`: Notify mode found 0.2.0; Install downloads it, installs, and "restarts" as
    0.2.0;
  - `downloading`: Auto mode is downloading it in the background, then waits, ready;
  - `ready`: downloaded and verified, waiting for Install;
  - `countdown`: Auto mode installs it after a 60 s countdown; Cancel stops it;
  - `error`: the last check failed, and every check fails;
  - `health`: the first node did not come back healthy from the last update
    (`UpdateInfo.health_failure`, and an `update_health_failed` event 1.5 s after load); a
    check finds nothing;

  add `&deb` for an installation that cannot update itself (the `.deb`: "Open releases page"
  instead of Install) and `&stalecheck` for the stale-check warning (no successful check for
  20 days). Saving the Off mode returns the updater to Idle, like the backend.

- the dashboard's Resources card: zebrad's process tree is sampled every 5 s while it has a pid
  (Starting, Running and Stopping). It opens its database for the first 10 s of every run (1.1
  cores, 180 MB/s read), then syncs at about 5.6 cores with 35 MB/s read and 95 MB/s written
  while its memory climbs from 2.4 to 6.4 GiB over 30 minutes; once the node reaches the tip
  (after about 47 minutes in the mock) it settles at 0.25 cores and 3.2 GiB. `?stalled` and
  `?nopeers` keep it at 0.1 cores, and `?crashloop` restarts the counters with every run. Stop
  the node to see the card's last-run line. The computer has 8 CPUs and 16 GiB, of which other
  programs use 0.6 to 0.9 cores and 5.2 GiB. `?os=macos` and `?os=windows` show those
  platforms' figures and labels (memory pressure on macOS; commit, handles, and no thread
  counts or parent links on Windows, which takes the tree from the job); Linux is the default.
  `?children` gives zebrad a `block_notify_command` that runs in cycles of three samples: an
  `sh` with `notify-block` under it, indented under their parents; then 40 `curl`s as well,
  more than a sample lists, so the table ends with "and 11 more"; then `notify-block` alone,
  orphaned, on a line of its own. With `?os=windows` every process has a line of its own. `?unreadable`
  reports CPU and I/O as refused by the OS: the CPU tile reads "not available" and the Disk
  tile "—" with "the system does not report them". `?readerpanic` makes the resource reader
  panic 30 s into the first run, as the backend's can: the samples stop while zebrad keeps
  running, and the card says it is not measured until zebrad's next run, which Restart
  starts. The card's three charts (CPU, memory and disk I/O, beside the computer's CPU and
  memory in use) and the Blocks behind and Peers charts draw the
  stored history `get_series` gives, over the range control: every 10 s the mock stores a row
  of every node and of the computer from its samples and statistics, as the backend's
  Recorder does (the last 6 h, which All reads at one row per 10 minutes), and the Dashboard
  asks for them at once and every 30 s. `?backfill` starts zebrad's run 45 minutes before the
  page loaded and hands the page its resource samples and the computer's of the 40 minutes
  before the load at once, stored as rows too, so the resource charts have history from the
  start. The computer's samples list the volumes of the nodes' data folders: `/` with the launcher's
  data folder has 212.4 GB free, which the Resources card's last line shows. Three
  flags put the dashboard's verdict into its resource rules: `?lowdisk` leaves 1.4 GB free on
  the main node's volume ("Disk almost full"), and
  `?lowdisk=low` 12 GB ("Disk space low" after a minute, at once with `&backfill`);
  `?lowmem` leaves other programs 4 % of the memory available (critical pressure with
  `&os=macos`; with `&os=windows` the commit charge is at 96 % of its limit too, but the
  available memory gives the reason) and brings `?backfill` along, so "Memory nearly
  exhausted" shows at once, with the Memory tile in the warning tone. `?lowmem=low` leaves
  8 % ("Memory low"; warning pressure with `&os=macos`), `?lowmem=commit` shows Windows'
  commit charge at 96 % with the memory available as usual ("Windows has committed 23 of 24
  GiB (96 %)"; it brings `?os=windows` along), and `?lowmem=restart` runs on an 8 GiB
  computer whose syncing zebrad holds most of it, so the verdict offers Restart.
  `?nofit` leaves 40 GB free beside the 248.3 GB of state while zebrad syncs Mainnet ("The
  chain may not fit" after a minute, at once with `&backfill`). With `?crashloop`, a crash
  then says what ran short: with `?lowdisk` the free space, and with `?lowmem` (or
  `=restart`) the memory, as the system kills zebrad with signal 9 instead of a panic (on
  Windows, and with `?lowmem=commit`, the commit charge);
- several nodes: `?herd` adds three nodes beside the mock's Stable zebrad: on Mainnet, Zakura
  catching up from a snapshot; on Testnet, a **Nightly Zebra** and a pruned Zakura at the
  tip. This makes the Testnet warning tone and the nightly channel warning visible together. The window shows
  the sidebar with its Mainnet and Testnet tabs, the overview of the chosen network (its problems
  strip with the open alerts, the Now table and the Over time chart), each node's pages and the add-node dialog. In the status
  document the main zebrad has had no inbound peer in 6 h beside a Zakura that has, and no
  Testnet node has had one (UNREACHABLE), so the Peers page's Churn card shows both captions. The dialog adds Zebra or Zakura on
  either network. Zebra's program is a bundled Stable, Beta or Nightly channel, a release or a
  file; Zakura's a release (picked first) or a file. Each channel is one radio line with its
  version and a short tag (Stable: recommended). When Beta or Nightly is not semver-newer than
  Stable, they collapse to one line, "Beta/Nightly: none newer than Stable", without blocking
  the others; in a node's Settings the database warning shows when the pick changes channel. The
  releases are v7.3.0 and v7.2.0 (Zebra) and v1.9.1 and v1.9.0 (Zakura); "Download now" takes
  2 s, listed as downloading, and verifies any tag that starts with `v` (another fails). With
  `?os=macos` or `?os=windows` no release is offered: "Zebra and Zakura publish Linux binaries
  only". File's Choose… picks `/usr/local/bin/zakurad`, which the check takes for Zakura
  (version 1.9.1, unverified) and refuses for Zebra ("this is zakurad, not zebrad"). The ports
  are the suggested ones, each editable, with 0 and a port given twice pointed out; edited
  ports are sent and checked as the backend does, and Zakura can be pruned. Add creates one
  more simulated node with its program, its own folder, ports and `zebrad.toml` (`zakura.toml`
  for Zakura, which the config editor edits as text), under the
  backend's rules: at most eight nodes, and a name, ports and data folder no other node has. Its data folder shows the free space there
  (212.4 GB in the launcher's data folder, with the low-space warning on Mainnet), and its
  Change… picks `/mnt/storage/zebra` (1,834.5 GB free). The herd's Zakura nodes run v1.9.1, kept
  as the page loads; a start of a node on a release not downloaded yet downloads it first,
  the strip reading "downloading <tag>…" with Stop alone offered, as the backend does, and the
  verdict, the sidebar and the overview's card reading it as starting. A node's
  Settings tab (Ctrl+7), for any number of nodes, renames it,
  turns its start at launch on or off, edits its stop grace, its network (while it is
  stopped), its data folder (Change… and Open), its program (the same picker, showing the one it
  runs) and its ports (checked as the backend does, short of probing: another node's port is
  refused under the ports, as a refused file is under the program), and offers "Restart now"
  while the node runs another program than its own or the run its ports changed in goes on
  (each mock run names its program, as the backend's does); it removes the node, keeping or deleting its data
  (the last node cannot be removed). The mock's own zebrad, the first node, can be removed too, after
  which a Testnet node may be first while the window stays on the network shown; with
  `?stale` its removal is refused while the zebrad from an earlier run is still there.
  `?herd&leftover` makes a removal that deletes the data leave the node's folder (or the first
  node's chain state) behind, as when the backend cannot delete a file: the node leaves the
  list and the error banner names what stayed. Every node has a Resources card of its own,
  sampled every 5 s while it has a pid: Zebra · Testnet uses 0.15 cores and 1.9 GiB, the
  pruned Zakura · Testnet 0.1 cores and 1.2 GiB, Zakura · Mainnet 3.2 cores and 4.4 GiB while
  it catches up; a zebrad the dialog adds uses what the mock's zebrad does at the tip. With `?herd` the computer has 16 CPUs and 32 GiB, and its figures count every
  node. The real backend has the same API and rules.
  With two nodes or more on the network shown (`?herd`) the sidebar also offers the Compare
  page under the overview (Ctrl+2). `?herd`'s nodes sync, so its one block-timing card says why
  there are none ("Needs 2 synced nodes on Mainnet that answer RPC: 0 synced, 2 answering");
  with `?attip` or `?agree` they are at the tip, with a block every
  25 s on each network, every node drawn from one distribution, every 97th block stale
  (`src/mock/perf.rs`), and among the latest blocks the last node showed every 7th untimed. Its
  baseline picker writes the mock's settings, which the next answer follows with a new `rev`,
  as it does a node added or removed on the network;
  with Zeal settings' "Measure block arrival" off, it reads "Arrival measuring is off · Zeal
  settings" (a link to the switch), no block comes
  after the one it was turned off at, and the page takes a new `rev`, as the backend's.
- the herd's agreement (docs/HERD.md): with two or more running nodes with a vote on the
  network shown, the overview's header line ends with "agree on 3,551,204" (or the herd's state in a few
  words), and when it asks for attention its sentence (who is behind, stuck or on another chain,
  with the fork's height) opens the problems strip; each counted node's row in the Compare
  page's Efficiency table says where it stands ("agrees"), the network's tab in
  the sidebar has a check, a warning mark or a cross for a problem, with the sentence in its
  tooltip, and a node's sidebar item has its state in its title. With fewer, a second node
  that is stopped included, the herd is off and none of these show. The mock runs
  launcher-herd's real engine every 5 s over its nodes' tips, answering the engine's
  `getblockhash` probes from a scripted chain (`src/mock/agreement.rs`). With `?herd` alone
  the Testnet nodes agree and the Mainnet nodes are still catching up.
  `?herd&agree` adds Zebra · Mainnet 2, puts the mock's zebrad and Zakura · Mainnet at the tip
  (it implies `?attip`), and the three agree; ten minutes of rounds run before the first view,
  so each scenario shows its state at once. `&agree=` picks a scenario:
  - `behind`: Zebra · Mainnet 2 fell 6 blocks behind and still advances (a warning);
  - `stall`: Zebra · Mainnet 2 is stuck where it was 16 blocks ago (a warning);
  - `fork`: Zebra · Mainnet 2 has been on a chain of its own for about 4 blocks: "Zebra ·
    Mainnet 2 is on a different chain since block …; your other 2 Mainnet nodes agree on block
    …" (a problem);
  - `race`: Zebra · Mainnet 2 holds a competing block at every new height, which is normal: the
    nodes agree;
  - `split`: Zebra · Mainnet and Zebra · Mainnet 2 split while Zakura still catches up, so no
    side has a majority: "Your Mainnet nodes disagree since block …, and Zeal can't tell which
    is right";
  - `impl`: Zakura · Mainnet is on a chain of its own: "Zebra and Zakura disagree since block
    …";
  - `channels`: Zebra · Mainnet 3, on Beta, is on a chain of its own: "Zebra Stable and Zebra
    Beta disagree since block …", a disagreement between channels rather than one node being
    wrong;
  - `restart`: Zebra · Mainnet 2 is restarting: "2 of your 3 Mainnet nodes agree …; Zebra ·
    Mainnet 2 is restarting";
  - `deepfork`: Zebra · Mainnet 2 is on a chain that split 1,500 blocks ago, past zebrad's
    rollback window;
  - `silent`: Zebra · Mainnet 2, a block ahead, does not answer the probes and is set aside;
  - `herdstall`: no node has had a new block for 5.5 min: "No new block on your Mainnet nodes
    for 6 min" (a warning), a problem 4.5 min later;
  - `replaced`: Zebra · Mainnet 2 still holds a block the others replaced: "Zebra · Mainnet 2
    is stuck on block …, which your other nodes replaced" (a warning, a problem at 10 min);
  - `pair`: no Zebra · Mainnet 2, and zebrad and Zakura · Mainnet are each on a chain of their
    own: "Zebra · Mainnet and Zakura · Mainnet disagree since block …: one of them may have
    lost touch with the network, or they disagree about the rules";
  - `otherchain`: Zakura · Mainnet catches up on another chain: "… is on another chain while
    it catches up: another network or a damaged database" (a problem).
- the Peers tab (Ctrl+4; docs/PEERS.md): a chip for each Running node on the selected node's
  network, all on at first, each a toggle that recomputes Overlap and Diversity from the
  report the page holds, without asking again; with `?rpcfail` the mock zebrad's chip has a warning
  mark and the failure's kind in its title. Connected gives each node about 16 peers, some
  shared; Address book shows the books as Waiting for 3 s, which the page asks about again
  every 5 s, then the mock zebrad's full book, with a few entries in an unknown state, so
  the state row offers "unknown". Another zebrad shows the set it gossips (the first refuses
  verbose, the others ignore it), and Zakura has no `getnodeaddresses`. Every address is in
  a documentation range (`src/mock/peers.rs`). A herd node's metrics page has only the
  address book's gauges, so its Makeup bar fills, and a Zakura node's has its P2P v2
  connections, which Overlap captions. Makeup and Churn draw every node's history, a column a minute
  (4 minutes over 4 h, the run's first without churn), asked again each minute with `since`.
  The map card offers the GeoIP download, which the mock runs in 8 s and builds in 2 while the
  page asks every 5 s, then places the entries in 12 cities, every 17th not placed; `?map` starts
  with the table installed, and `?crawl` turns Network crawling on, so Mainnet's map has the
  reachable nodes' rings, the crawl's lines and its cost, and its block origins a block every
  25 s over the last 2 h (every 9th not placed, every 5th heard from one node, one tag that is
  markup, which the list shows as text).
  Overlap compares the chosen nodes' sets, and Diversity counts them, with the mock's group
  prefixes and agents;
- the chain: the default mock syncs and does not follow the tip. `?attip` puts zebrad at the
  tip near block 3,551,000 (past NU7, a block every 25 s); `?tip=<h>` does the same at height
  `h`. The dashboard's best block is the node's own, and its pools, supply, difficulty and
  active upgrade come from a rough model of the chain at the node's height
  (`src/mock/details.rs`).
  The mock's zebrad runs on its node's network as it was when it started, as zebrad does, until
  the node restarts.

The flags are read from the query string once, when the page loads; the table at the top of
[`src/mock.rs`](src/mock.rs) lists every one.

## Node channels and offline documentation

Zebra nodes choose Stable, Beta or Nightly when they are created. Stable is the
default and recommended channel. Beta and Nightly are each selectable only
when their semantic version is newer than Stable; otherwise they share one
line, "Beta/Nightly: none newer than Stable", a non-fatal state that leaves
Stable selectable, and a node already on one keeps running it. Each channel is
one radio line with its version and a short tag; the short commit and pin date
are its tooltip. Node settings can switch a node's channel, with a warning shown
once the pick changes it: an older zebrad cannot reopen a newer database format. At the current pins Beta and Nightly are older
than Stable and not offered, so a node on either can be switched to Stable but
not back. A separate node and data folder is the safe way to try another
channel.

The Docs tab exposes Book, Config and Changes through
`AppState::open_docs(DocsSection)`, for a node on a bundled zebrad (its program
has a channel): other nodes have no Docs tab, as the strip's version is a
release-notes link only for a bundled zebrad. Every node
has a config editor under Settings → Advanced: a Zakura node's edits its `zakura.toml` as text. Its typed API wrapper calls the backend's
`get_node_docs(node)` command and receives `NodeDocs`. In Tauri those paths
identify absolute local HTML resources generated from the node's exact pinned
Zebra commit, and the view embeds the selected page through the local asset
protocol. The browser mock returns illustrative paths and renders self-contained
inline documents instead, exercising the same sandboxed iframe without file
resources. Both follow the UI's light/dark theme. Released documentation
requires no remote network and the iframe has no Tauri IPC access. Every
generated book, Config and Changes page and every fallback has a per-document
CSP allowing mdBook's local/inline styles and scripts, `self`/`data:` images and
local search fetches to `self`, while denying remote origins, frames, objects,
media, workers, forms and base URIs. External hyperlinks remain available.

The mock covers channel selection and the unavailable Beta and Nightly states,
channel details, all three documentation sections and their loading/error states. In
particular, `?herd` includes a Nightly Zebra node on Testnet so the channel and
network warnings can be reviewed together.

## Build

```sh
cd ui
trunk build --release   # writes ui/dist
```

Release builds use the `release-wasm` profile from the root `Cargo.toml` (size over speed),
selected by `data-cargo-profile-release` in `index.html`, then `wasm-opt -Oz`.

## How Tauri embeds it

The Tauri app (`src-tauri`) points at this crate:

```json
"build": {
  "beforeDevCommand": { "script": "trunk serve", "cwd": "../ui" },
  "devUrl": "http://localhost:1420",
  "beforeBuildCommand": { "script": "trunk build --release", "cwd": "../ui" },
  "frontendDist": "../ui/dist"
},
"app": { "withGlobalTauri": true }
```

`withGlobalTauri` is required: `src/tauri.rs` binds by hand (no `tauri-sys`) to
`window.__TAURI__.core.invoke`, `window.__TAURI__.event.listen` and `window.__TAURI__.core.Channel`.
The CSP must allow `'wasm-unsafe-eval'` in `script-src`. `frame-src` lists the loopback
origins the shared Grafana URL rule accepts (`http://127.0.0.1:* http://localhost:*`, see
`launcher_types::is_loopback_http_url` and `docs/GRAFANA.md`) and the local asset origins
used by offline node documentation. The docs iframe is sandboxed and receives no Tauri IPC
capability; only the `get_node_docs` command resolves resource paths. trunk puts a small
inline module script in `index.html` to load the wasm; Tauri adds hashes for inline scripts
to the CSP when it serves the bundled assets.

## Layout

| File | What |
| --- | --- |
| `src/main.rs` | Entry point: mounts the app in the browser, on the website once its session is read; the native build only prints a hint |
| `src/tauri.rs` | `#[wasm_bindgen]` externs to `window.__TAURI__`, JSON-compatible (de)serialization |
| `src/backend.rs` | Which backend the page has (`Backend`, detected once: Tauri's global, the website's `<meta name="zeal-web">`, or else the mock), and `invoke_raw` and `listen_raw`, through which `tauri.rs`'s calls go to Tauri or to `web.rs`; `can_write`, false only in a website viewer's session (`WebSession`'s `role`, `web::is_admin`), whose forms are read-only (Zeal settings as plain values, and the node Settings' fields with its config editor, so a viewer makes no draft to undo; the browser mock plays one with `?viewer`) and whose pages show no control that changes anything and a "read-only" badge beside Sign out (the server refuses those commands anyway). On the website, for every role, the shell also leaves out what only works on the server's own screen: the Grafana and Docs pages (`Tab::visible`: their tabs, links and shortcuts), the verdict's folder and update actions (`Action::shown`), Zeal settings' updates, tray and alert URL fields (the webhook's hash instead), copy diagnostics, the open-folder buttons, the first run, the update banners and the bundled channels. A server with no node, none yet or none left, shows the overview, which says so, and no node page, by shortcut either (`Tab::or_home`); the nodes' states go with them (`AppState::clear_nodes_at`) |
| `src/web.rs` | The website's backend (docs/WEB.md): each command as `POST /api/v1/invoke/<cmd>` (200 the value, 422 the command's error, 401 the sign-in page, any other status a fixed message); while the page is shown, `web_poll` every 5 s (every second while one of its writes runs, and once after) feeds the `nodes`, `status`, `herd` and `owns` (what headless.toml owns, `AppState::owns`) handlers what changed and the `tick` handler its full tick (a key the answer lacks feeds nothing), and `log_history` every second the log streamed; the server clock's offset (the largest of the last 12 samples); the session's answers (launcher-types' `WebSession`) to the first-run, update and release questions. Its pure parts are tested natively |
| `src/api.rs` | One typed function per backend command or event, Tauri, website or mock (on the website the pickers ask for a path on the server, `open_path` opens only its web pages, and the update and window events never come); the node commands and events carry the node's id, and the `tick` event (`on_tick`), every 5 s, each changed node's statistics, details, metrics and resources under its id, and the computer's resources |
| `src/mock.rs`, `src/mock/` | The fake backend for `trunk serve`; its values go through the same JSON round trip as Tauri payloads. `nodes.rs` is the node-scoped API, the node list's rules and the ticks (every 5 s, and at once on `set_ui_visible`: what changed, like the backend's), `herd.rs` the light simulation of every node but the first, `peers.rs` the peer reports and history, `status.rs` the status document's figures (each node's figures now from the samples and statistics its Dashboard shows, none while it is not running, Zakura pruned with less data than an archive zebrad; the figures over a node's life, its sync and its efficiency the same round ones for every node, so no figure is bold and a screenshot ranks no node above another), and `resources.rs` the resource samples and the rows `get_series` reads, pure and tested natively |
| `src/app.rs` | Shared state (`AppState`: the node list from `list_nodes` and the `nodes` event, matched by id, the selected node and `open_docs(DocsSection)`), backend subscriptions (each tick's node values go to the node with their id, dropped before the list arrives), `set_ui_visible` from `visibilitychange`, once the list is in and for each new node, `shown` from `visibilitychange` and Zeal's own `window_shown`, the log subscription of the one node whose Dashboard or Logs page is shown while the page is (`log_target`, `LogStreams`), with a gap marker's lines asked of `log_history` (not on the website, where they are lost), the 1 Hz clock (`now`, still while the page is hidden, and shown again until the tick it asks for lands), the shell with `Tab::Docs`: the sidebar and the node header for any number of nodes (the overview is home; the Compare page needs two nodes on the network shown, `Tab::or_home`; Ctrl+digit follows the sidebar's order, `Tab::SHORTCUTS`), the pages and the first-run wizard. Only the page on screen is mounted (Overview, Dashboard, Peers, Logs, Grafana with its frame, Docs), except the pages that hold an unsaved draft, the node's Settings (its fields and the config editor) and Zeal settings, which stay mounted and are hidden instead (`Tab::stays_mounted`); a page's late answers land after it went (the node's state outlives it), and a command's failure then goes to the banner. A node that leaves the list takes its state with it (`NodeState::dispose`), once the list, the selection and the tab no longer name it |
| `src/node_state.rs` | One node's state: what the backend reports about it and the histories and log analysis the UI keeps for it. A tick's values and the first status read go through it: the read is not applied over a `status` event that came meanwhile. It keeps its log and analysis while another node is shown, and its next subscription's replay adds to them, counting no line twice. It keeps its last details once they go (`last_details`) for the Dashboard's chain details, until Delete node data forgets them with its statistics and metrics histories (`forget_chain`, which also starts a Dashboard on screen's series over: `chain_forgotten`), and where the Dashboard's asks for its peer list stand (`peer_ask`: one out, the last one failed): the page is mounted only while it is shown, and the node outlives it. Its log badge counts the warnings and errors of the backend's counts since its Logs page was looked at, whatever run logged them (the counts' total of every run, which a new run carries on), streamed or not. Its signals live under a reactive owner of its own, a root that no view's cleanup reaches wherever the node was made, and so do its config effect and its status read (`NodeState::within`): the shell disposes of them all when the node leaves the list (`NodeState::dispose`); a status read still out then stops, and a log batch or a gap's lines that land later are dropped |
| `src/node_summary.rs` | A node's state in a few words, for the sidebar and the overview. Pure, tested natively |
| `src/herd_view.rs` | The herd as the window shows it: the overview's sentence and state words, a node's state on its card, the network tab's mark and the words a sidebar item's title gains, from the `herd` event's `HerdView`. Pure, tested natively |
| `src/mock/agreement.rs` | The mock's herd: launcher-herd's engine every 5 s per network over the mock's nodes, with the `agree=` scenarios' scripted chain |
| `src/theme.rs` | Light and dark appearance: resolves the setting against the system preference and applies it to the document |
| `src/clock.rs` | The current time from JavaScript's `Date` (`SystemTime::now()` panics on wasm), on the website plus the server clock's offset; `sleep`, a `setTimeout` to await, which the website's polls and the mock share |
| `src/clipboard.rs` | Copying text to the system clipboard |
| `src/format.rs` | Display helpers: numbers, durations, relative times, exit classes. Pure, tested natively |
| `src/log_view.rs` | The Logs page's data model: a capped, de-duplicated buffer in `seq` order, dropped-line markers and where `log_history` starts to fill them (`gap_start`), level and text filters. Pure, tested natively |
| `src/insights.rs`, `src/insights/fields.rs` | Log analysis: sync stage, problems, startup milestones and activity counts folded from the log stream; tolerant readers for the fields of a zebrad line. Pure, tested natively |
| `src/series.rs` | The Dashboard's series of the stored history (`get_series`): what it asks for every 30 s and from where, the points it keeps of the range's span (another node or span and a deletion of the node's data start them over), and the charts and changes over a range built from them, in memos built again only when an answer brings new points. Pure, tested natively |
| `src/stats_history.rs` | The `NodeStats` samples since the launcher opened (4 h), for the dashboard's rates and the verdict. Pure, tested natively |
| `src/metrics_history.rs` | The metrics snapshots since the launcher opened, each reduced to `KEPT_FAMILIES` and its `peers` gauges (4 h of the backend's 30 s reads), for the dashboard's derived series and the gauges it shows. Pure, tested natively |
| `src/resource_history.rs` | The newest 15 minutes of samples of the node's process tree (180, counted, so a stopped node keeps its last run's), for the Resources card's one-minute rates, process table and last-run line, and the resource rules. Pure, tested natively |
| `src/machine_history.rs` | The computer's samples (4 h), for the Resources card's CPU busy over the last minute and the episodes of the disk and memory rules, carried past the samples it lets go. Pure, tested natively |
| `src/charts.rs`, `src/charts/line_chart.rs`, `src/charts/activity.rs`, `src/charts/widgets.rs` | Inline SVG line charts (crosshair, keyboard navigation, table view, a log y axis with ticks at 1, 2 and 5 of each decade, and pairs of a node's values as dots, one path each, with their trend as a line; a node's colour is its place in its network's list, `chart-series-1` to `-8`); the column chart (up to 60 columns of stacked layers above and below a zero line, one path and a pattern per layer, the column under the pointer or picked by the keys, table view), which draws the log's lines per minute; stat tiles, the compact empty state, the sync meter and the range control; the geometry is pure and tested natively |
| `src/grafana_url.rs` | Builds the URL the Grafana tab embeds from the saved Grafana URL, the picked dashboard, time range, refresh and theme. Pure, tested natively |
| `src/config_form.rs`, `src/config_form/schema.rs` | zebrad's configuration as a form: the schema of every key the bundled zebrad accepts, values read from `zebrad.toml` with `toml_edit`, validation, and edits written back into the same document. Pure, tested natively; a test pins the schema to the `zebrad generate` fixture |
| `src/config_view.rs` | Helpers for the config editor's file pane: changed lines, where a key is written, how far to scroll. Pure, tested natively |
| `src/components/` | `nav.rs` (the arrow keys, badges and network pill the sidebar and the node header share), `sidebar.rs` and `herd_header.rs` (the shell, for any number of nodes), `add_node.rs` (the add-node dialog, which the first run opens on Zakura's details with `AddPreset`), `program_picker.rs` (where a node's program comes from: a bundled channel, a release with its state, or a checked file), `ports_editor.rs` (a field per port role), `status_strip.rs` (phase, progress, Start/Stop/Restart), `stale_banner.rs`, `updates.rs` (update banner, buttons, "Check for updates", recovery panel), `update_mode_choice.rs` (radio buttons shared by the wizard and Zeal settings), `config_form.rs` (the two-view configuration editor), `log_insights.rs` (analysis cards), `reset_config.rs`, `tooltip.rs` |
| `src/pages/` | The pages (`overview.rs`, its problems strip in `overview/problems.rs`, its Now table with the Total row and Zeal's line in `overview/table.rs`, the Over time chart in `overview/overlay.rs`), `performance.rs` (docs/PERF.md, "The Compare page": a network's `get_perf_view` every 30 s while shown, its points merged by `seq` and the page taken only when `rev` or `seq` moved; the baseline picker, the banner, the headline, distribution and reliability; its parts by block in `performance/blocks.rs`: the tables by size and by transactions, and the latest 10 blocks; the Efficiency and Peers table in `performance/efficiency.rs`; the common range it asks for on demand in `performance/common.rs`), `dashboard.rs`, `peers.rs` (the Running nodes of a network compared: chips, the set, the book's state row, and their asks every minute while shown, again every 5 s for a book still waiting, the history's with `since`; its cards in `peers/`: `map.rs`, with the land `land.path` that `scripts/land-path.py` draws, and its block list `blocks.rs`, `makeup.rs`, `churn.rs`, `overlap.rs` and `diversity.rs`), `logs.rs`, `docs.rs` with the Book/Config/Changes sections and sandboxed themed iframe, `grafana.rs`, `configure.rs`, `node_settings.rs`, `settings.rs`) and the first-run wizard (`first_run.rs`, its steps in `first_run/steps.rs`; the shell mounts nothing behind it), and the website's sign-in page and its Sign out button (`sign_in.rs`: the token is sent only in a secure context, kept only in the field, a 403 names the proxy's `Host` as the cause, the title names the server only once a session told its name, and the page reloads after sign-in and sign-out) |

Every history keeps its samples in the order of their dates. A sample dated before the newest one kept means the wall clock stepped back, and every sample kept was taken before it by a time not known: the statistics, metrics and computer histories start again from it, so no rate, delta or episode spans the step. The resource history, whose rates measure the run's own clock, drops only the samples dated after it.

The crate also compiles natively so `cargo clippy --workspace --all-targets` and
`cargo test --workspace` cover it; the native binary only prints a hint. Check the wasm build with
`cargo clippy -p ui --target wasm32-unknown-unknown`. CI runs that and `trunk build --release` on
every pull request (`.github/workflows/ci.yml`), so a dependency or an API that does not exist on
wasm fails there, not in the bundle build after the merge.
