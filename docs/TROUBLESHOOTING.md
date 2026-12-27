# Troubleshooting

Start with **Zeal settings → Help → Copy diagnostics**: it copies the launcher and bundled zebrad
versions, the OS, the settings, the last 200 lines of the launcher log and, for every node,
its channel, resolved sidecar, status, managed `zebrad.toml` and the last 200 lines of its
zebrad log to the clipboard, ready to paste into an issue. A log that was just rotated, or
a launcher log that a new day just started, is continued from the file before it.
It never includes the RPC cookie, and credentials in the Grafana URL are redacted, as are the
values of credential keys (names ending in `password`, `secret`, `token`, `cookie`,
`private_key` or `secret_key`, such as Zakura's `zakura_node_secret_key`) in the config
files and log lines. The zebrad log lines can hold peer IP addresses
([PEERS.md](PEERS.md#what-zeal-keeps)): read the text before you post it in public. If the
clipboard cannot be written, the text is shown below the button to copy by hand.

The logs live in the app log directory: `~/.local/share/org.zfnd.zeal/logs`
(Linux), `~/Library/Logs/org.zfnd.zeal` (macOS),
`%LOCALAPPDATA%\org.zfnd.zeal\logs` (Windows). The launcher writes one
`launcher.<date>.log` per day (14 kept); zebrad's output goes to `zebrad.log`, rotated at
10 MB. A node added later keeps its `zebrad.log` in its own folder, `nodes/<id>` in the
app's data directory. If the launcher cannot start at all, an error dialog names this
directory.

## No tray icon (Linux)

On Linux the tray icon needs `libayatana-appindicator3` (a dependency of the deb, bundled
in the AppImage) and a desktop that shows AppIndicators. Stock GNOME does not: install
the "AppIndicator and KStatusNotifierItem Support" extension (Ubuntu ships it enabled).
On Linux the icon only has a menu (Show, Start zebrad, Stop zebrad, Quit; Start zakurad and
Stop zakurad for a Zakura node; with several nodes, Start all and Stop all); clicking it does
nothing else, and it shows no tooltip.

If the library is missing, the launcher logs that it could not create the tray icon,
and closing the window quits (stopping every node) instead of hiding it. If the library is
present but the desktop does not show the icon, closing the window hides it while zebrad
keeps running: start the launcher again to bring the window back, or turn off
**Zeal settings → General → Keep running in the tray when the window is closed**.

Without a session D-Bus (WSL without systemd, a session started without `dbus`), closing
the window quits too, and the launcher log says so: a second launch cannot reach the
running launcher there (it is refused as "another Zeal is already running"), so a hidden
window could not come back if the desktop draws no icon. A launch while the launcher is
quitting waits until it has stopped its nodes and exited, then starts; a second launch
meanwhile is refused as soon as the first one starts.

## Not enough disk space

The first run shows the free space where the chain state will go. Mainnet state needs
hundreds of GB and keeps growing; Testnet needs much less. If the drive is too small,
choose a data directory on a larger drive before starting the node; existing state is
not moved, so delete it afterwards if you no longer need it (see
[UNINSTALL.md](UNINSTALL.md#delete-node-data)). zebrad fails when the disk fills up.

## A port is already in use

Before it starts zebrad, the launcher checks the node's ports; zebrad also stops with
"already in use" when another program holds one of them. Either way the launcher shows
the node as failed ("a port zebrad needs is already in use", with the port in the log)
and does not retry. Free the port, or give the node another one in the node's **Settings →
Ports**, which refuses a port another node or program holds, then press Start. The config
editor (Settings → Advanced) shows the ports read-only: the launcher manages the RPC, metrics
and health addresses and keeps the P2P port it gave the node (the editor changes only its
address). If the port was found taken when a config save restarted zebrad, that edit was not saved: free
the port, save it again, then press Start (see
[Config change rolled back](#config-change-rolled-back)).

| Port | Used for |
| --- | --- |
| 8233 (18233 Testnet) | P2P |
| 8232 (18232 Testnet) | RPC, loopback |
| 9999 | metrics, loopback |
| 8080 (18080 Testnet) | health (`/ready`), loopback |

These are a single node's ports. A node added later gets ports no other node has, moved
up by 10,000 from the defaults and kept off the other network's defaults (28233 and 28232
for a second Mainnet node, 19999 for a second node's metrics, 28080 for its health port),
shown in its Settings tab.

The usual cause is a second zebrad, for example one started from a terminal. Find it with
`lsof -i :8233` (Linux, macOS) or `Get-NetTCPConnection -LocalPort 8233` (Windows). The
health port is often the one taken: 8080 is a common port for web development servers,
proxies and containers, and 18080 is Monero's P2P port.

## A node stays Starting

A node is Starting from the moment the launcher starts zebrad until zebrad's RPC answers on
the node's RPC port; then it is Running. No log line decides it, so a
`[tracing] filter = "warn"` set in the config editor does not keep a node Starting. A start waits
at most 30 s for the RPC: then the start returns with the node still Starting, so the node
can be removed (a start under way refuses that). Stop works meanwhile, and ends the start
without an error. For those first 30 s the launcher shows no RPC problem while
zebrad is not listening yet; after that the node's RPC problem says why its calls fail:

- refused: zebrad has not opened its RPC port yet. Opening the state, or upgrading its
  database, can take minutes; zebrad's log shows what it is doing. After 5 minutes the
  node shows "Slow start".
- the cookie cannot be read: zebrad has not written it yet.
- a timeout: zebrad listens but is too busy to answer.

If zebrad exits meanwhile, the node shows how it ended, as for any run.

## Database likely already open

Another zebrad is using the same state directory, which is locked. The launcher does not
retry. Close the other zebrad.

If it is the launcher's own zebrad from an earlier run (the launcher crashed or was
killed), the launcher finds it through its pid file at the next start and shows a banner
instead of starting a second one: "A zebrad from an earlier Zeal run is still running
(pid …), so Zeal cannot start its own." (a zakurad, for a Zakura node). Its **Stop
it and start** button terminates that zebrad and starts a fresh one; or wait for it to exit
by itself, or end it yourself: the banner goes away within a second of it exiting.
Until then the node reads "An earlier zebrad is still running" on its overview card and
"blocked" in the sidebar, with a red status dot there and in its header, and the tray
counts it as blocked by an earlier run, not stopped: the tray's Start all leaves it.
Removing the node is refused while that zebrad runs: the launcher checks the pid file
again once the node is stopped, so the removal never leaves it running unseen. The node's Settings →
Delete chain data is refused too, even before a start has met it: that zebrad has the chain
open, so deleting it would free none of its space. Both refusals name its program
(zakurad for a Zakura node) and pid.

The launcher never reuses a terminal zebrad's state directory, so otherwise this means two
launchers or a manual zebrad pointed at the launcher's data dir.

## The state database could not be opened (Zakura)

Zakura ends with `cannot open state database at "<folder>"` for anything that stops RocksDB
opening its database, and does not say which: another zakurad using the folder, a folder it
cannot write, a full or failing disk, or a broken database. Zeal does not retry. Check that
no other zakurad runs on the node's data folder (one Zeal started earlier shows the banner
above), that you can write to the folder the line names, and that the disk has room. If all
three hold, the database may be broken: remove the node with "Delete its chain state" in
the node's Settings → Remove and add it again.

## Channel or database version is incompatible

A newer Zebra can upgrade a node's database, after which an older one cannot
reopen it. The node's Settings can switch its Stable, Beta or Nightly channel, and
warns about this. At the current pins Beta and Nightly are older than Stable,
so neither is offered: Stable 8.0.0 moves a node's database from `state/v29` to
`state/v30`, which they do not read. A node already on either keeps running it
and can be switched to Stable, which reads its state, but not back. Do not work
around this by renaming sidecars or pointing one node at another node's data
folder.

To try another channel without that risk, add a separate Zebra node with its own
empty data folder and ports. Stable is the recommended channel. Beta and Nightly
are each selectable only when their semantic version is newer than Stable;
otherwise the channel appears unavailable and disabled without blocking the
others. Both prerelease
channels carry a warning with their version, short commit and pin date.

After a launcher update, each previously running node must also report its own
channel's expected zebrad base version through RPC. When the build metadata
reports a commit hash, that hash must also match the channel pin. A base-version
or reported-commit mismatch fails the health check promptly instead of waiting
for the timeout. Reinstall the intended release, do not replace individual
sidecars, and use **Copy diagnostics** if the mismatch persists.

The Docs tab is offline in released builds: its Book, Config and Changes pages
come from the same pinned commit as the node's channel and need no remote
network. Every generated and fallback page has a per-document CSP that blocks
remote origins and permits only the local assets and search connections mdBook
needs. If one of these local pages is missing or blank, capture diagnostics and
report the channel and launcher version rather than looking for a proxy or
connectivity fix. Development builds use small fallback resources until the
`zebra-docs` artifact is generated.

## Going back to an older Zeal

A Zeal refuses a `launcher.json` written by a newer one and leaves it as it is; the error
names the file. A Zeal from before that check moves a file it cannot read to
`launcher.json.corrupt` instead and starts again with one node. Before a newer Zeal first writes over the file, it
keeps it as it was next to it, as `launcher.json.v<version>` (`launcher.json.v4` for the
last Zeal without health ports). To go back: quit Zeal, move `launcher.json` aside, rename the
copy to `launcher.json`, and open the older Zeal. Nodes added after the upgrade are not in the
copy; their data folders stay where they are.

## A chain state from v0.0.0-alpha.4

Zeal does not import the chain state the v0.0.0-alpha.4 prototype (or a zebrad you ran
yourself) left in zebrad's default cache dir: `~/.cache/zebra/state` (Linux),
`~/Library/Caches/zebra/state` (macOS), `%LOCALAPPDATA%\zebra\state` (Windows). To reuse it,
stop the node and move that `state` folder by hand to `<data folder>/state/state` (Settings shows
the node's data folder), while nothing is there yet. Otherwise delete it to free the space,
unless a zebrad you run yourself still uses it.

## Blank window on Linux

Some GPU drivers (often NVIDIA, or VMs) leave the WebKitGTK window blank. Start the
launcher with the DMA-BUF renderer disabled:

```sh
WEBKIT_DISABLE_DMABUF_RENDERER=1 zeal-app
```

For the AppImage: `WEBKIT_DISABLE_DMABUF_RENDERER=1 ./zeal_<version>_x86_64.AppImage`.
The deb installs the binary as `/usr/bin/zeal-app`. To make the setting permanent
for the desktop entry, copy the `.desktop` file the package installs under
`/usr/share/applications/` to `~/.local/share/applications/` and prefix its `Exec=` line
with `env WEBKIT_DISABLE_DMABUF_RENDERER=1`.

## macOS: "cannot be opened" (Gatekeeper)

Release builds are signed and notarized and should open normally. If macOS still blocks
the app, check the download as described in [SECURITY.md](SECURITY.md#verifying-a-download).
Unsigned development or nightly builds open through System Settings → Privacy & Security
→ Open Anyway (the exact wording differs between macOS versions).

## Windows: SmartScreen warning

A new signing identity may show "Windows protected your PC" until it builds reputation.
Choose More info → Run anyway after checking the signature
(`Get-AuthenticodeSignature`).

## Firewall prompt for port 8233

zebrad listens for peers on `[::]:8233` (P2P; `18233` on Testnet). The first time a
node starts, macOS and Windows ask whether to allow incoming connections for its
`zeal-zebrad`, `zeal-zebrad-beta` or `zeal-zebrad-nightly` sidecar; the first-run screen
warns about this prompt. Allowing it helps the network; denying it still lets your node
sync through outbound connections. RPC and metrics are loopback-only and never need a
firewall rule. To change your answer later:
Windows Security → Firewall & network protection → Allow an app through firewall; macOS
System Settings → Network → Firewall → Options.

## Node stopped: release too old

On Mainnet, zebrad refuses to run a number of days after its release that each release
sets (56 for 7.0.0, 7 for 7.3.0, 32 for 8.0.0), and warns before that.
The launcher shows a countdown, then a blocking card. A node more than 4 weeks behind, such
as one in its first sync, shows no countdown until it is within 4 weeks of the network: until
then its own estimate of the network's height can be well off, by about 0.5 % of how far
behind it is, which is days for a node in its first sync. Install the latest launcher
release, or let the updater do it: with updates set to Notify or Auto (Zeal settings → Zeal updates), a
banner at the top offers **Install** when a new launcher is available; in Auto mode the
update is downloaded in the background and, once the halt is under 14 days away or zebrad
has halted, installed after a 60 s countdown that **Cancel** stops. The halt card itself
has **Check for updates**. The `.deb` cannot update itself and shows **Open releases
page** instead, and so does a launcher in a folder it cannot write: an app run straight
from its disk image (copy it to Applications first) or an AppImage in a folder such as
`/opt`.

## Config change rolled back

If zebrad rejects an edited config, or exits because a port the edit set is already
taken, the launcher restores the previous file, restarts zebrad, and shows zebrad's
error. Fix the key named in the error (or pick a free port) and save again.

If the restart after a save is refused before zebrad runs (a port in use, a zebrad from an
earlier launcher run, a program that cannot be started), the launcher puts the previous
file back and leaves zebrad stopped; the save bar says so and keeps your edit as an unsaved
draft. Free the port or end the old zebrad, save again (with zebrad stopped, the save only
writes the file), then press Start. Pressing Start first runs zebrad with the old file.

If you quit Zeal while a save restarted zebrad, Zeal restores the previous file before it
exits; if Zeal was killed or the computer shut down then, the next launch restores it.
Either way the edit is kept as `zebrad.toml.abandoned` next to the node's `zebrad.toml`,
whose path the node's Settings → Advanced shows, with an "Open folder" button on the desktop;
copy what you need from it there.

## Peers: "no getnodeaddresses"

The Peers page lists address books with `getnodeaddresses`, which Zebra PR #12847 adds and no
release has yet. A node without it (every zebrad release so far, or Zakura) says "zebrad 8.0.0
has no getnodeaddresses: its address book cannot be listed" or "Zakura has no getnodeaddresses"
under Address book, which cannot be picked once no chosen node has the method. Its connected
peers, churn and makeup still show. To compare books, run a zebrad built with the method as the
node's program ([MULTI-NODE.md](MULTI-NODE.md#picked-programs)): Zeal asks each run afresh.
"Refuses verbose" or "ignores verbose" means the node has the method but lists only the
addresses it gossips, which have no states ([PEERS.md](PEERS.md#address-books)).

## Observability stack (Prometheus and Grafana)

The optional Prometheus and Grafana stack in [`observability/`](observability/README.md)
is behind most blank Grafana tabs and empty panels. The launcher's Dashboard and Logs
tabs work without it. The commands below use the Docker Desktop form; on Linux add
`-f docs/observability/docker-compose.linux.yml` after the first `-f`.

### The stack does not start

- `docker compose up` ends with "dependency failed to start" and names the Prometheus
  container as unhealthy: Prometheus did not pass its health check, usually because
  `prometheus.yml` (or `prometheus.linux.yml`) does not parse after an edit. Read
  `docker compose -f docs/observability/docker-compose.yml logs prometheus`; the first
  error line names the file and line.
- "Bind for 127.0.0.1:3000 failed: port is already allocated" (or 9090), or on Linux a
  service that exits at once with "address already in use": see
  [Port 9090 or 3000 is already in use](#port-9090-or-3000-is-already-in-use).
- A pull error: the first start downloads the two images and needs the network.

### The Grafana tab is blank or says the page refused to connect

Work down the list:

1. Is the stack running? `docker compose -f docs/observability/docker-compose.yml ps`
   should list `grafana` as `Up … (healthy)`. Nothing listed: start it (the README has
   the commands). `(unhealthy)` or restarting: `… logs grafana`.
2. Is the URL right? The hint under the toolbar names the URL the tab uses, and "Open in
   browser" shows whether that Grafana answers outside the launcher. The URL must start
   with `http://127.0.0.1:` or `http://localhost:`; the stack's port is 3000 unless you
   moved it. Change it with the toolbar's "Change".
3. Does Grafana allow framing?

   ```sh
   curl -sI http://127.0.0.1:3000/login | grep -i x-frame-options   # should print nothing
   ```

   If a header is printed, `GF_SECURITY_ALLOW_EMBEDDING` did not reach the container:
   `docker compose -f docs/observability/docker-compose.yml up -d --force-recreate grafana`.
   A Grafana that is not this stack needs the settings in
   [observability/README.md](observability/README.md#how-the-launcher-embeds-grafana).
4. On macOS, whether WKWebView loads `http://127.0.0.1:3000` inside the launcher's
   `tauri://localhost` page (mixed content) has not been verified yet; if it is blocked,
   use "Open in browser".

### The frame shows a login page

Anonymous access is off. This should succeed without credentials:

```sh
curl -sf http://127.0.0.1:3000/api/dashboards/uid/zebra-overview > /dev/null && echo ok
```

If it does not, `GF_AUTH_ANONYMOUS_ENABLED` did not reach the container; recreate it as
above. Whether anonymous Viewer works inside the sandboxed iframe has not been verified
yet on an installed bundle on any OS. Logging in inside the iframe may not persist,
because Grafana's session cookie is `SameSite=Lax` and the launcher page is a different
site; log in from a browser instead.

### Prometheus target DOWN, dashboards show "No data"

Open <http://127.0.0.1:9090/targets> and look at the `zebrad` job.

**UP, but a panel is empty.** The panel may query a metric zebrad 8.0.0 does not export
([known gaps](observability/README.md#known-gaps-with-zebrad-800)), or one zebrad has
not recorded yet: checkpoint metrics exist only during the checkpoint phase of the
initial sync, RPC metrics after the first request. If the dashboard's job picker (top
left) shows a job other than `zebrad`, pick `All` or `zebrad`. Prometheus keeps 15 days
of data, so a node that was off shows a gap, not an error.

**DOWN.** The target's "Error" column says why:

- "connection refused" and zebrad is not running: metrics are served only while zebrad
  runs. Start it in the launcher, then check `curl -s http://127.0.0.1:9999/metrics | head`.
  The target recovers at the next scrape (10 s).
- "connection refused" on Linux while zebrad runs: the stack was started without
  `docker-compose.linux.yml`. On the bridge network Prometheus scrapes
  `host.docker.internal`, which is the host's bridge address, and zebrad listens on
  `127.0.0.1` only. `docker compose -f docs/observability/docker-compose.yml down`, then
  `up -d` with both `-f` files.
- DOWN on Docker Desktop (macOS, Windows): Prometheus scrapes `host.docker.internal:9999`,
  Docker Desktop's name for the host. Whether that reaches a service bound to `127.0.0.1`,
  as the launcher binds zebrad's metrics, has not been verified yet; the stack has only
  been run on Linux. If the target stays DOWN with zebrad running, try Docker Desktop's
  host networking (Settings → Resources → Network → Enable host networking) with the Linux
  override, and please report the result in an issue so the README can record it.

### Port 9090 or 3000 is already in use

`docker compose up` fails with "port is already allocated" (Docker Desktop), or on Linux
Grafana or Prometheus exits at once with "address already in use" (see `… logs grafana`).
Find the holder with `lsof -i :3000` (Linux, macOS) or
`Get-NetTCPConnection -LocalPort 3000` (Windows); 3000 is a common development-server
port, 9090 another Prometheus. Stop it, or move the stack's port:

- Docker Desktop: change the host side of the `ports:` mapping in `docker-compose.yml`,
  for example `"127.0.0.1:3001:3000"`. The container ports and the health checks stay as
  they are.
- Linux: in `docker-compose.linux.yml`, change `GF_SERVER_HTTP_PORT` for Grafana, or
  `--web.listen-address` and `PROMETHEUS_URL` for Prometheus. The health checks in
  `docker-compose.yml` probe `127.0.0.1:9090` and `127.0.0.1:3000`, which on the host
  network are the moved ports, so add the same `healthcheck:` block with the new port to
  that service in the override, or it stays unhealthy and Grafana does not start.

Then `up -d` and, for Grafana, set the launcher's Grafana URL to the new port.

### The raw metrics page

zebrad serves its metrics as plain text at <http://127.0.0.1:9999/metrics> while it runs
(the launcher sets `metrics.endpoint_addr`; loopback only, so only this machine can read
it). Open it in a browser or run `curl -s http://127.0.0.1:9999/metrics | less`. Each
metric has a `# TYPE name counter|gauge|histogram` line followed by its samples; the
names are zebrad's dotted names with underscores. Use it to see whether a metric a panel
queries exists at all, or to read a value without Prometheus and Grafana.
