# Zeal

A desktop app for installing and running [Zebra](https://github.com/ZcashFoundation/zebra),
the Zcash Foundation's Zcash node. A group of zebras is called a zeal. The project was
called Zebra Launcher until November 2026.

## Installation

1. Download the installer for your system from the
   [releases page](https://github.com/ZcashFoundation/zebra-launcher/releases). The
   `v0.0.0-alpha.*` releases there are from the previous prototype and are no longer
   maintained.
2. Run the installer.

| System | Download |
| --- | --- |
| Linux x86_64 and arm64, glibc 2.35 or newer (Ubuntu 22.04, Debian 12 and later) | `.AppImage` (updates itself) or `.deb` (notifies about updates) |
| macOS 12 or later, Apple Silicon and Intel | `.dmg` |
| Windows 10 or 11, x64 | `-setup.exe` (installs for the current user) |
| A Linux server, x86_64 and arm64, glibc 2.35 or newer | `zeal-headless-*.tar.gz`, Zeal without a window, run under systemd ([HEADLESS.md](docs/HEADLESS.md)) |

On Linux the `.deb` package and the command are `zeal-app`, because Debian and Ubuntu already
have a `zeal` package (the Zeal documentation browser); the menu entry says Zeal.

All builds are 64-bit. On Windows, stopping the node (Stop, Restart, a config change, or
quitting the launcher) terminates zebrad at once instead of asking it to shut down, so it
skips its own shutdown steps: a windowless parent cannot deliver the Ctrl-C that zebrad
handles there. Linux and macOS stop it gracefully with `SIGTERM`. A zebrad change that
fixes this on every platform (shutdown when its stdin closes) is proposed upstream; see
[ARCHITECTURE.md](docs/ARCHITECTURE.md#process-control-per-os).

## What it does

- Runs the bundled `zebrad` as a supervised child process: start, stop and restart from
  the window or the tray, graceful shutdown, crash backoff, and a clear reason when
  zebrad cannot run (bad config, port in use, database locked, end of support).
- **Several nodes:** up to eight zebrad nodes side by side, on Mainnet and Testnet, each
  with its own data folder, ports, configuration and logs; an overview of each network's
  nodes with their recent alerts, and a dialog that adds a node with ports no other node uses
  ([MULTI-NODE.md](docs/MULTI-NODE.md), [ALERTS.md](docs/ALERTS.md)).
- **Dashboard:** a health verdict with the actions that fix it, the node's sync, peers,
  uptime and chain size in one line, sync progress with the block rate and the time left to
  the tip, the node's CPU, memory, disk I/O and processes, charts of those and of blocks
  behind the tip and peers from the history Zeal keeps on disk, over the last 15 minutes,
  hour or 4 hours or all of it (the peers by direction in the table while the dashboard was
  shown), this run's events, a count of the log's problems that opens them on the Logs page,
  and the node and chain details behind a disclosure.
- **Peers:** the peers of a network's Running nodes, up to eight, side by side: their
  connected peers or, from a zebrad with `getnodeaddresses`, their address books by state,
  how much the nodes' sets overlap, the history of each book and of its peers joining
  and leaving ([PEERS.md](docs/PEERS.md)), and a world map of their peers and books by place,
  from a GeoIP table downloaded on request and read on this computer, with the reachable nodes
  and where each new block was first announced, with its pool tag, while the opt-in Network
  crawling is on ([MAP.md](docs/MAP.md)).
- **Compare:** with several nodes, a sidebar page per network that sets them side by side:
  each node's efficiency (sync time and cost per block, the cost at the tip), its cost over the
  blocks all of them synced, and how soon each synced node sees a new block and how fast it
  answers `getblock`, against a baseline you pick ([PERF.md](docs/PERF.md)).
- **Logs:** zebrad's output with level, target and text filters, match highlighting,
  and an analysis panel, closed until you open it (deduplicated warnings and errors, each a
  filter for the list, and lines per minute).
- **Grafana:** your own Grafana embedded, with a picker for the 14 Zebra dashboards the
  repository ships, a time range and a refresh interval ([GRAFANA.md](docs/GRAFANA.md)).
- **Node settings:** every field of a node on its Settings tab; under Advanced, zebrad's settings as a form beside the live `zebrad.toml`, with an
  explanation of each one; a form edit rewrites only its line in the file, the file can
  also be edited as text, and saving validates, restarts zebrad and rolls back
  automatically when zebrad rejects the change.
- **Headless:** `zeal-headless` runs the nodes a config file names on a Linux server, under
  systemd, with the status document over HTTP and alerts to a webhook
  ([HEADLESS.md](docs/HEADLESS.md), [ALERTS.md](docs/ALERTS.md)). Its website serves this same
  interface to a browser signed in with a token: an admin has every control, a viewer reads
  ([WEB.md](docs/WEB.md)).
- **Terminal view:** `zeal-headless top` shows the nodes like `top`, locally or over ssh,
  from this computer's status document or another Zeal's website
  ([HEADLESS.md](docs/HEADLESS.md#terminal-view)).
- **Zeal settings:** app-wide settings only; each node's are on its Settings tab and the
  Grafana URL on the Grafana page. Zeal updates (off, notify, automatic) with the updater's
  state in one line; the tray and the theme (on the website, each browser's own); opt-in
  Network crawling (off by default: every reachable Zcash node then sees this computer's IP;
  [MAP.md](docs/MAP.md#network-crawling)) and measuring block arrival while two synced nodes
  share a network (on by default: about 60 tip probes a minute and 2 calls per block to each
  measured node; [PERF.md](docs/PERF.md#cost)), each stored as it changes; the alerts'
  webhook, heartbeat and digest and the status server, saved together; and Help: Copy
  diagnostics for bug reports, Open logs folder and Zeal's version.

## Documentation

- [Architecture](docs/ARCHITECTURE.md)
- [Development](docs/DEVELOPMENT.md)
- [Grafana dashboards](docs/GRAFANA.md) and the [observability stack](docs/observability/)
- [Headless](docs/HEADLESS.md), [its website](docs/WEB.md) and [alerts](docs/ALERTS.md)
- [Releasing](docs/RELEASING.md)
- [Security](docs/SECURITY.md)
- [Troubleshooting](docs/TROUBLESHOOTING.md)
- [Uninstall](docs/UNINSTALL.md)

## Developer setup

Rust only: no Node, npm or pnpm. See [DEVELOPMENT.md](docs/DEVELOPMENT.md) for the
prerequisites per platform, the quality gate and the test setup.

```sh
scripts/dev-sidecar.sh                    # builds a fake zebrad for development
cargo install --locked trunk tauri-cli    # once
cargo tauri dev
```

`trunk serve` in `ui/` shows the UI alone against a mock backend at
http://localhost:1420.

## Release

Stable uses [`ZEBRAD_VERSION`](ZEBRAD_VERSION), [`ZEBRAD_COMMIT`](ZEBRAD_COMMIT) and
[`ZEBRAD_DATE`](ZEBRAD_DATE); Beta and Nightly use the corresponding
[`ZEBRAD_BETA_*`](ZEBRAD_BETA_VERSION) and [`ZEBRAD_NIGHTLY_*`](ZEBRAD_NIGHTLY_VERSION)
pins. Stable and Beta use Zebra's verified release binaries on Linux and source builds
from the pinned release tag on macOS and Windows. Nightly builds from the pinned Zebra
`next` commit on every platform. Binaries are never committed; see
[SIDECARS.md](docs/SIDECARS.md) for the sources and verification.
Releases are built, signed and published by the workflow described in
[RELEASING.md](docs/RELEASING.md).
