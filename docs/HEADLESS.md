# zeal-headless

`zeal-headless` is Zeal without a window, for a Linux server: it runs the nodes its config file
names, serves the status document over HTTP and sends the alerts to a webhook
([ALERTS.md](ALERTS.md)), on the same core as the desktop app (`launcher_core::zeal::start` in
headless mode). It runs under systemd, or by hand.

It is Linux only, as Zebra and Zakura publish Linux binaries only: built for another system it
only says so and exits 2.

## Install

Each release has `zeal-headless-<version>-x86_64-unknown-linux-gnu.tar.gz` and
`zeal-headless-<version>-aarch64-unknown-linux-gnu.tar.gz` (glibc 2.35 or newer), listed in its
`SHA256SUMS`, which the release workflow signs with cosign (`SHA256SUMS.sigstore.json`), and with
a build provenance attestation ([SECURITY.md](SECURITY.md#verifying-a-download)). Each holds the
binary, `zeal-headless.service`, `install-headless.sh` and `headless.example.toml`
([systemd](#systemd)), and this file.

Download the tarball, `SHA256SUMS` and `SHA256SUMS.sigstore.json` into one folder, then check the
signature, the checksum and the provenance before unpacking:

```sh
TAG=v<version>
cosign verify-blob SHA256SUMS --bundle SHA256SUMS.sigstore.json \
  --certificate-identity "https://github.com/ZcashFoundation/zebra-launcher/.github/workflows/release.yml@refs/tags/$TAG" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
sha256sum -c --ignore-missing SHA256SUMS
gh attestation verify zeal-headless-<version>-x86_64-unknown-linux-gnu.tar.gz \
  --repo ZcashFoundation/zebra-launcher \
  --signer-workflow ZcashFoundation/zebra-launcher/.github/workflows/release.yml \
  --source-ref "refs/tags/$TAG"
tar -xzf zeal-headless-<version>-x86_64-unknown-linux-gnu.tar.gz
cd zeal-headless-<version>-x86_64-unknown-linux-gnu
```

From a checkout: `cd ui && trunk build --release`, then `cargo build --release -p zeal-headless`,
which embeds the UI for [the website](#the-website).

## Commands

| Command | What it does |
|---|---|
| `zeal-headless [run] [--config PATH]` | Runs until SIGTERM or SIGINT; SIGHUP applies the config again ([Reloading](#reloading)) |
| `zeal-headless check [--config PATH]` | Checks the config, and applies it to `<data>/launcher.json` as a start would without saving it, so that a node whose kind, network or `prune` changed, or a port another node holds, is refused as the start would refuse it. Prints the plan, with the [warnings](#warnings) on stderr, then exits 0, or 2 with the mistake, a `launcher.json` from a newer Zeal included. A `launcher.json` this user cannot read is only noted |
| `zeal-headless notify-test [--config PATH]` | POSTs one TEST alert to the webhook, in its format, and GETs the heartbeat URL once, then prints each HTTP status, never the URL: `webhook   200`, `heartbeat not set`. Exits 0 when each URL set answered 2xx, 1 otherwise or with neither set. It uses the alert settings a start would: `launcher.json`'s, the file's `[alerts]` over them, then the environment's URLs |
| `zeal-headless token admin\|viewer` | Prints a new random token for the website, `zeal_a_` (or `zeal_v_`) and 43 characters, once, and under it the line for `[web]`: `admin_token = "sha256:<64 hex>"`, the token's sha256. Only that line goes in the file: the token is for the browser's sign-in, and is shown nowhere else. It reads and writes no file, and needs no running Zeal |
| `zeal-headless top [--config PATH] [--url URL [--token-file PATH]] [--once]` | Shows the nodes in the terminal, like `top`: this computer's status document, or with `--url` another Zeal's website ([Terminal view](#terminal-view)). Exits 0 when quit (or `--once` printed its frame), 1 when no document came within 10 s, the sign-in was refused or there is no terminal, 2 for a wrong argument, a URL or token it refuses, or `status_addr = ""` without `--url` |
| `zeal-headless --version` | Prints the version, and on a second line the UI the website serves: `ui <16 hex>`, or `ui: placeholder` for a build without one ([The website](#the-website)) |

The config is `--config`, else `$ZEAL_CONFIG`, else `/etc/zeal/headless.toml` if it exists, else
`~/.config/zeal/headless.toml` (`$XDG_CONFIG_HOME`).

| Exit code | Meaning |
|---|---|
| 0 | Stopped cleanly |
| 1 | Zeal could not start, a second signal cut the stop short, or `notify-test` got no 2xx |
| 2 | The config is invalid, or `launcher.json` is from a newer Zeal (or this is not Linux) |
| 3 | Another `zeal-headless` holds the data folder (`<data>/zeal.lock`) |

## Config

The file is TOML, at most 1 MiB. A key it does not know is an error, so a typo exits 2 instead
of being ignored. The whole file is checked before anything starts.

```toml
data_dir = "/var/lib/zeal"           # default: $STATE_DIRECTORY, else $XDG_DATA_HOME/zeal-headless
name = "bench-1"                     # default: the hostname; starts each webhook text
status_addr = "127.0.0.1:9900"       # "" serves nothing
revive = true                        # default true

[alerts]
webhook_url = ""                     # better: ZEAL_WEBHOOK_URL in an EnvironmentFile
webhook_format = "text"              # "text" or "json"
heartbeat_url = ""
digest = true
unreachable = true

[releases]
keep = 2                             # newest stable releases offered per kind, 1 to 10
follow = []                          # ["zebrad", "zakura"] runs them as nodes (Follow mode)
follow_network = "mainnet"
follow_prune = true                  # Zakura only
follow_min_free_gb = { zebrad = 350, zakura = 40 }

[perf]
enabled = true                       # default true
baseline = { mainnet = "zebrad-v8-0-0" }   # default: each network's first zebrad node with figures

[map]
crawl = false                        # Network crawling: every reachable Zcash node sees this IP
geoip = false                        # true downloads DB-IP's GeoIP table when it is missing and
                                     # each month: 84.5 MB a month, about 1 GB a year

[web]
listen = "127.0.0.1:9901"            # the website; "" turns it off
admin_token = ""                     # "sha256:<64 hex>", from `zeal-headless token admin`
viewer_token = ""                    # optional read-only token, from `zeal-headless token viewer`

[[node]]
id = "zebrad-v8-0-0"
kind = "zebrad"                      # "zebrad" or "zakura"
program = { release = "v8.0.0" }     # or { file = "/opt/zebrad-main/zebrad" }
network = "mainnet"                  # "mainnet" or "testnet"
# ports = { p2p = 28233, rpc = 28232, metrics = 19999, health = 18080 }   # each optional

[[node]]
id = "zakura-v1-9-1"
kind = "zakura"
program = { release = "v1.9.1" }
network = "mainnet"
prune = true                         # Zakura only
```

| Key | Rule |
|---|---|
| `data_dir` | An absolute path. Zeal's files and each node's folder (`nodes/<id>`) go there |
| `name` | 1 to 64 characters, none a control |
| `status_addr` | An address and port. A loopback one by default; another is served with a warning ([ALERTS.md](ALERTS.md#status-server)) |
| `revive` | A node that gave up is started again an hour later, doubling to a day ([MULTI-NODE.md](MULTI-NODE.md#revive-after-a-give-up)) |
| `[alerts]` | As in [ALERTS.md](ALERTS.md#webhook); a key left out takes headless's default, in which `unreachable` is on |
| `[releases] keep` | How many of each kind's newest stable releases Zeal offers and keeps |
| `[perf]` | [Perf measuring](PERF.md#figures): `enabled`, on by default, and `baseline`, the node each network's others are compared with (`mainnet`, `testnet`), by default its first zebrad node with figures ([PERF.md](PERF.md#figures)). A key left out takes its default. `check` prints the baselines and refuses one that names no node of its network, unless follow mode makes nodes there; a start refuses it too, and a reload keeps the running config |
| `[map]` | `crawl`: [Network crawling](MAP.md#network-crawling), as the desktop's setting, off by default. `geoip`: keep [DB-IP's GeoIP table](MAP.md#geoip) current, off by default; on, Zeal downloads it when it has none and once the month has turned, and after a failure, as before DB-IP publishes the month, tries again a day later, a day that passes while the computer sleeps included (within a minute of the wake). Setting it on is the consent to those downloads |
| `[releases] follow*` | [Follow mode](#follow-mode), off by default. `follow`: the kinds, `"zebrad"` and `"zakura"`. `follow_min_free_gb`: up to 1,000,000 per kind; a kind left out keeps its default. The file's nodes and `keep` times the kinds followed make at most 8 |
| `[web]` | The website. `listen`: an address and port, not `status_addr`'s (exit 2), nor its port where either is `0.0.0.0` or `[::]`. The website stays off until `admin_token` is set and Zeal restarts. `admin_token` and `viewer_token`: `sha256:` and 64 lowercase hex digits, as `zeal-headless token` prints them, the viewer's not the admin's (exit 2); `""` or left out is not set. `check` prints `web http://127.0.0.1:9901/, admin token set, viewer token not set`, or `web off`, and never a hash |
| `[[node]]` | At most 8. `id`: 1 to 40 of `a-z`, `0-9` and `-`, starting with a letter and not ending with `-`, and neither `zeal` nor `machine`, which name Zeal's and the computer's history. `program`: a release tag, or an absolute path to a binary, which is not verified. A bundled zebrad is refused: it is desktop-only. A port left out is given a free one at the first start and kept |

`ZEAL_WEBHOOK_URL` and `ZEAL_HEARTBEAT_URL`, when set and not empty, override the file's URLs
and `launcher.json`'s while Zeal runs. They are never saved: unset one and restart, and its URL
is gone. They are checked as the file's are: one that does not parse as a URL with a host
(`http://:8080/hook`, a port over 65535) makes `check` and a start exit 2. The URLs are secrets: neither `check` nor the log names them (`check` shows the first 8 hex
digits of their sha256), and a mistake in the file is shown by its line and column, not its text. Every `ZEAL_*` variable is removed from the nodes' environment.

### Warnings

`check` prints these on stderr, and a start logs them, without exiting:

- The file or its folder can be written by group or others (`chmod go-w`): whoever can write it
  names the programs Zeal runs and the website's tokens.
- `[web] listen` is not a loopback address: the hop from the proxy to Zeal is plain HTTP, so
  only the proxy's address may reach it through the firewall.
- `[web] listen` is `launcher.json`'s `status_addr` too, or its port where either is `0.0.0.0`
  or `[::]`, when the file sets none: the website cannot listen there.
- No `admin_token`, unless `listen = ""`: the website is off until one is set with
  `zeal-headless token admin`, then Zeal restarts.

### The file and launcher.json

At each start the file is applied to `<data>/launcher.json`, which keeps everything Zeal needs
between runs, ports given at the first start included:

- A node the file names takes its program and the ports the file gives. Its kind, network and
  `prune` are fixed: a change is refused (exit 2), so give the node another id.
- A node the file named before and no longer names leaves the list. Its folder, with its chain,
  stays in `<data>/nodes/<id>`, and naming it again takes it back.
- A node the file never named, one added on the website say, stays as it is. A node follow mode
  made that the file names becomes the file's: follow mode no longer touches it.
- `status_addr`, `[alerts]`, `[perf]` and `[map] crawl` apply when the file sets them; left out,
  `launcher.json` keeps its value. A fresh data folder serves the status document at `127.0.0.1:9900`. `revive` is on
  unless the file turns it off.

What the file names is the file's, and changes only through the file and a reload. The website
shows it read-only, tagged "set in headless.toml" (each `web_poll` says what the file owns:
[WEB.md](WEB.md#what-headlesstoml-owns)), and refuses a change to it with 422 and the reason.
Nodes and settings carry no owner of their own in `launcher.json`: the owner is worked out from
the file applied each time.

- On a node the file names, or one follow mode made while it runs the node's kind on its
  network, an admin may start, stop and restart it, rename it, edit its zebrad.toml and delete its
  data. Removing it, moving its data folder, changing its program, ports or network, or turning
  off its start at launch, gets 422: its Settings tab shows those read-only and has no Remove
  node. Follow mode keeps the `[releases]` keys Zeal started with: a
  change waits for a restart.
- A node added on the website, or one follow mode made and no longer runs, is the website's:
  neither a start nor a reload touches it.
- `status_addr`, `[alerts]`, `[perf]` and `[map] crawl` can be seen but not changed when the file
  sets them; left out, the website changes them and a reload keeps them.
- `[map] geoip = true` in the file Zeal started with keeps the table current: the map offers no
  download or Cancel (Cancel gets 422).
- The webhook and heartbeat URLs, from the file, the environment or `launcher.json`, are neither
  shown nor changed on the website.

### Reloading

On SIGHUP (`systemctl reload zeal-headless`) the file is read again and applied to the running
nodes in the same way:

- The website's `admin_token` and `viewer_token` apply first, as soon as the file is read, even
  while an earlier reload still stops its nodes, and the log says `web: tokens reloaded` when
  they changed. The rest applies one reload at a time, from the newest file read. The sessions signed in with a hash that
  its role's key no longer holds end ([WEB.md](WEB.md#tokens)).
- A node the file no longer names is stopped and removed, its folder kept, even the last one.
- A node whose ports changed is stopped, side by side with the removals and before any node is
  added or changed, so that another node may take its old ports in the same reload; then it
  starts on the new ones. A node whose program alone changed is restarted with it; any other
  node runs on. A node that had given up with a revive scheduled, or was stopping to restart,
  starts on them too. A node that was stopped, or had failed for good, takes its new ports or
  program and stays as it was: its next start uses them.
- A node follow mode made that the file names becomes the file's at once, running on: follow
  mode no longer touches it, even with a removal it planned before the reload. One whose
  removal had already begun goes all the same, and the log says so.
- A new node is added and started. One the file names again finds its folder, with its chain,
  where it was left.
- `[alerts]` applies at once: the next alert goes to the new URL, in the new format. The
  environment's URLs are read at the start only (as systemd reads `EnvironmentFile`), and still
  win over the file's. `[perf]` applies at the Alerts task's next tick, and `[map] crawl` at
  once: the crawler starts or stops. Only the settings the file sets change: one the website
  set that the file leaves out stays. The website refuses a change to those the file sets as
  soon as they apply, while the reload still stops nodes.
- A new `name`, `status_addr`, `revive`, `[releases]`, `[map] geoip` or `[web] listen` key,
  and an `admin_token` added or removed (the website listens only with one), waits for a
  restart, which the log says. Each reload compares these keys with what Zeal started with,
  so it says so again while the change still waits, and not once the file is changed back.
- The log says `SIGHUP: reading the config again` at each SIGHUP, `SIGHUP: the file's settings
  apply; its nodes follow` once the settings applied (the nodes' stops may still take their
  grace), and `SIGHUP: config applied` once the reload is done: its nodes added, changed and
  removed, and their starts begun. Reloads sent while one applies take the newest file read: one line
  each for the reads, and one apply after the current one.

A file that cannot be read or breaks a rule is logged as an error and changes nothing: the
running config stays. A new `data_dir` (the log names the folder that waits for a restart), or a
node whose kind, network or `prune` changed, is logged as an error and changes nothing but the
tokens: the rest of the running config stays. A node that cannot be added, changed or removed
(one still starting cannot be removed) is logged, and the rest applies; a later SIGHUP tries it
again, and a node the file no longer names can be removed on the website meanwhile. A change refused for a port another change of the reload frees is tried again once that
one is made, but two nodes cannot swap ports in one reload (move one to a free port first): a
node stopped for new ports it cannot have starts again on its old ones. A restart that fails (a
release that cannot be downloaded) leaves a node whose program alone changed running as it was,
with the new program saved for its next start; one stopped for new ports fails as a start does.

## Running

At the start `zeal-headless` takes the data folder's lock, applies the config, starts
[the website](#the-website) and the nodes set to start at launch (every node the file names),
and tells systemd it is ready. Logs go to stderr without colours, filtered by `$ZEAL_LOG`
(`info` by default, the `RUST_LOG` syntax); an event about a node goes to that node's log in its
folder too. The nodes' own output stays in their folders (`nodes/<id>/zebrad.log`).

On SIGTERM or SIGINT it stops taking the website's connections, stops every node, side by side, each within its stop grace (60 s, then it
is killed), writes the history's last rows, and waits up to 10 s for the webhook's outbox to
empty; then it exits 0. An alert left in the outbox is sent after the next start. A second
SIGTERM or SIGINT during the stop kills the nodes at once and exits 1.

## The website

The website serves the desktop's interface to a browser, at `[web] listen` (`127.0.0.1:9901` by
default). It listens only once `admin_token` is set, from the start after the config is applied.
An address it cannot bind, one another program holds say, is logged as a warning, and Zeal runs
without the website, as with the status server. Serve it to other computers through a reverse
proxy that does TLS, on a hostname of its own.

Sign-in, sessions and the routes under `/api/`, which run the desktop's commands, are in
[WEB.md](WEB.md), with the reverse proxy's setup. The table's last three rows apply to them too.
At `SIGTERM` the website takes no new connection, and the writes in flight on the ones it has
end (10 s at most) before the nodes stop.

| Request | Answer |
|---|---|
| `GET /` or a file of the UI | 200 with the file, or 304 when `If-None-Match` names its ETag. The JavaScript, wasm and CSS are sent as gzip only, with `Content-Encoding: gzip` and `Vary: Accept-Encoding`: a request whose `Accept-Encoding` lacks `gzip` gets 406 |
| Another path | 404 |
| Another method than GET (OPTIONS included) | 405, with `Allow: GET` |
| No `Host`, two, or one that is not a name or an IP with an optional port | 400, before any of the below |
| A path over 256 bytes or a query over 512 | 414 |
| A `GET` with a body | 400 |

- **Caching.** A file whose name holds trunk's content hash (`ui-<hash>_bg.wasm`, `styles-<hash>.css`)
  is cached for a year as `immutable`. The page itself is `no-cache`, checked again at each load
  by its ETag, and the icon is kept for a day.
- **Headers.** Every answer the website makes carries a `Content-Security-Policy` that allows
  only the website's own files, its one inline loader script by its sha256, and no framing,
  with `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, and
  `Cross-Origin-Opener-Policy` and `Cross-Origin-Resource-Policy` of `same-origin`. No CORS
  header: no other site may read it.
- **Bounds.** At most 64 connections at once; HTTP/1.1 only, no h2c; a request head of at most
  8 KiB and 32 header lines (431 past them) that arrives within 5 s, which also closes a
  kept-alive connection that sends nothing; a client that takes nothing of its answer for 30 s
  is dropped (the status server's bounds, [ALERTS.md](ALERTS.md#status-server)).

The UI is embedded at build time: `cargo build -p zeal-headless` embeds `ui/dist`, or the folder
`$ZEAL_WEB_DIST` names (absolute, or relative to the checkout's root), as `trunk build --release`
left it. A file whose name starts with a dot is
skipped; a symlink, another kind of file, a type other than html, js, wasm, css and png, or an
index without exactly one inline script breaks the rules. Only `$ZEAL_WEB_DIST` makes a UI that
breaks them fail the build. Without it, no `ui/dist`, or a `ui/dist` that breaks them (`trunk
serve` leaves one, with its reload script), makes the build warn, the website serve a page that
says so, and `--version` say `ui: placeholder`. Release builds embed the release's UI.

## Terminal view

`zeal-headless top` is a small view of the nodes, like `top`, for a terminal or an ssh session.
It is part of the same binary, needs no running website, and only reads, except an admin's
start, stop and restart over `--url`.

```text
zeal-example · local · Testnet · 1 running · 1 failed · agree on 3,160,000 · updated 0 s ago
bench-1: failed:port_in_use · STALLED bench-1: failed at 3,100,000 after 3 restarts

Node                           Sync           Peers CPU   Memory    Chain      Disk I/O   Network
> zebrad-testnet               3,160,000 tip      8   1.2     1 GiB    25.0 GB   3.0 kB/s   4.0 kB/s
  bench-1                      failed             —     —         —     4.0 GB          —          —
  Total                                               1.3   1.1 GiB    29.0 GB   5.1 kB/s   4.0 kB/s
Zeal: 0.05 cores · 61 MiB · writes 2.1 kB/s
```

- **Header:** Zeal's name, the source (`local`, or over `--url` the host and the role, such as
  `127.0.0.1:9901 · admin` or `127.0.0.1:9901 · viewer (read-only)`), the network shown, how
  many nodes are running and in each other state, the herd ("agree on 3,160,000", or a few
  words for a split or a stall), and the document's age. With no answer for 15 s it starts
  with "no answer since HH:MM:SS UTC" and keeps the last document on screen. When the line is
  too wide, Zeal's name goes first, then the herd, then the counts.
- **Problems line:** each node that is not healthy, cause first (`failed:<class>`, restarting,
  RPC not answering, no peers, stalled), then the herd's split, stall or degraded state, then
  the open alerts. "No problems" when there are none, and "+N more" past two lines.
- **Now table:** the Overview page's columns (Node, Sync, Peers, CPU, Memory, Chain, Disk I/O,
  Network) for the network shown, a Total row of the nodes and Zeal, and a line with Zeal's
  own CPU, memory and writes. Rates below 1 kB/s read `B/s`, so each fits its column.
- **Footer:** the keys, or "read-only" without an admin's controls.

| Key | What it does |
|---|---|
| `q`, Ctrl-C | Quits (`Esc` too, on the table) |
| `↑`/`↓`, `k`/`j` | Selects a node |
| `Enter` | The node's detail: status, version, program, uptime, restarts, sync, peers in and out, ports, data folder and size, and as many recent log lines as fit |
| `Esc` | Back to the table |
| `n` | The next network |
| `r` | Fetches at once, though not within 1 s of the last fetch |
| `s`, `x`, `R` | Start, stop or restart the selected node, after `y` to confirm (any other key cancels). Only for an admin token over `--url` |

**This computer.** By default it reads the status server's document, `GET /status`. The
config is found as for `zeal-headless` itself ([Commands](#commands)), and the address is
headless.toml's `status_addr`, else launcher.json's, else `127.0.0.1:9900`; a wildcard address
is read on loopback. With `status_addr = ""` there is no status server: use `--url`. The
ports and data folder come from launcher.json, read every 30 s, and show as — when this user
cannot read it. The status document has no logs: the detail says to use `--url` or
`journalctl -u zeal-headless`.

**Another Zeal.** `--url` reads it through [its website](WEB.md), at `https://` or plain
`http://` to this computer only. To reach a server's website on its loopback, tunnel it:

```sh
ssh -N -L 9901:127.0.0.1:9901 server &
ZEAL_TOKEN=... zeal-headless top --url http://127.0.0.1:9901
```

The token comes from `$ZEAL_TOKEN` or `--token-file PATH` (trimmed), never from an argument,
which other users can read: `--token` is refused. `top` signs in as a page does
([WEB.md](WEB.md#sign-in-and-sessions)), with the website's origin, keeps the token in memory
only to sign in again when the session ends, and never prints it. A viewer token is
read-only; an admin token adds `s`, `x` and `R`.

**Load.** One request at a time, every 2 s: the status document, and every 30 s the node list.
Over `--url`, the open detail also asks for its node's new log lines every 2 s (at most 200
kept), so `top` makes at most about one request a second, less than one website tab on its
Logs page.

**Scripts.** With `--once`, or when stdout is not a terminal, it prints one frame as plain text,
without the footer, `$COLUMNS` wide (at least 80, else 100), and exits.

**Terminal.** It fits 80x24 and works over ssh. In a smaller terminal it says how big the
table needs it rather than showing cut-off figures; the detail still shows. `NO_COLOR` (set and not empty) turns the
colours off: the selected row is shown by reverse video and a `>`, and every verdict is a word.
It uses the alternate screen and no mouse, and restores the terminal when it quits, on a panic,
and on SIGINT, SIGTERM or SIGHUP. Node names, alerts and log lines have their control
characters replaced, so they cannot move the cursor.

## Follow mode

Off by default. With `follow = ["zebrad", "zakura"]`, Zeal runs the newest stable releases of
each kind as nodes on `follow_network`, as consmon does: the window of `[releases] keep`
releases ([MULTI-NODE.md](MULTI-NODE.md#releases)). Once a minute, from a minute after the
start:

- A release new in the window gets a node `<kind>-<tag>-<network>` (`zebrad-v8-0-0-mainnet`) in
  `<data>/nodes`, running that release, set to start at launch, pruned if it is a Zakura and
  `follow_prune` is on, and started at once. Only when the volume of `<data>/nodes` has
  `follow_min_free_gb` free for it beyond what each node follow mode made, the newer releases'
  new nodes in the same minute included, may still take of its own `follow_min_free_gb` (a node
  made a minute ago is nearly empty; their chain states are the Recorder's sizes, taken every 10
  minutes, a node made since or a state too large to size as empty); otherwise VERSIONS says
  "not started: low disk" once, with the free space left after that, and the node is made once
  there is room.
- A node follow mode made whose release left the window (superseded, or published over 120 days
  ago), or on Mainnet is retired (a Mainnet node halted at its end of support, or at a newer
  release's), is stopped and removed **with its data**: two archives take about 600 GB. No
  older release takes a retired one's place, and the test networks keep running it. One still starting is removed at a later minute.
- A release of the window whose download or verification has failed for 2 days is unavailable:
  VERSIONS says so, its node is removed as above, and none is made for it until a download of it
  verifies. How long each has failed survives a restart (`<data>/zeal/follow.json`, read up to
  1 MiB), and so does which releases VERSIONS already said were not started.
- Each change raises a VERSIONS alert ([ALERTS.md](ALERTS.md)).

Follow mode touches only the nodes it made. A node the config file names, one with the id it
would give, and one it made on another network or of a kind it no longer follows are never
changed or removed. Nor does it make a node in a folder it finds in `<data>/nodes`, as one the
file dropped keeps its chain there: VERSIONS says "not started" once, and the node is made once
the folder is gone. A node it adds that cannot be set up or saved takes its new folder with it,
so the next pass tries again. A kind whose window is empty, as before its release list was first fetched,
is left as it is, and so is everything with `follow = []`: turning follow mode off leaves the
nodes it made running. From the next start, a node follow mode made and no longer runs, being
off or following another kind or network, is the website's to remove
([WEB.md](WEB.md#what-headlesstoml-owns)).

## systemd

[`dist/zeal-headless.service`](../dist/zeal-headless.service) runs it as the user `zeal`, with its
data folder in `/var/lib/zeal` (`StateDirectory`, mode 0700, as `launcher.json` holds the file's
webhook URLs) and the URLs in `/etc/zeal/secrets.env`.
[`dist/install-headless.sh`](../dist/install-headless.sh) installs, upgrades and uninstalls it.
Run it as root from the unpacked folder. `--dry-run` prints each command instead of running it,
and `--root DIR` puts every path under `DIR`, for a test. Where systemd is not running, in a
container say, it skips `systemctl` and says so.

### Install

```sh
sudo ./install-headless.sh install
sudo systemctl enable --now zeal-headless
```

`install` can be run again. It adds the `zeal` user if it is missing, installs the binary and
the unit, and copies `headless.example.toml` to `/etc/zeal/headless.toml` and an empty
`/etc/zeal/secrets.env` (mode 600) only when those files are missing: it never overwrites them.
Then it checks the config as the service would. The example runs no node: add one (or follow
mode) and an `admin_token` ([Config](#config)), and put the URLs in `secrets.env`, before or
after the start (`systemctl reload zeal-headless` applies them). By hand, the same steps are:

```sh
sudo useradd --system --user-group --shell /usr/sbin/nologin --home-dir /var/lib/zeal --no-create-home zeal
sudo install -m 755 zeal-headless /usr/local/bin/
sudo install -m 644 zeal-headless.service /etc/systemd/system/
sudo install -d -m 755 /etc/zeal
sudo install -m 644 headless.example.toml /etc/zeal/headless.toml
printf 'ZEAL_WEBHOOK_URL=https://hooks.example.com/...\n' | sudo install -m 600 /dev/stdin /etc/zeal/secrets.env
sudo systemctl daemon-reload
sudo -u zeal env STATE_DIRECTORY=/var/lib/zeal /usr/local/bin/zeal-headless check --config /etc/zeal/headless.toml
sudo systemctl enable --now zeal-headless
```

The full path to `check` keeps it from depending on sudo's `secure_path`.

### Upgrade

From the newer release's unpacked folder:

```sh
sudo ./install-headless.sh upgrade
```

It replaces the binary and the unit, checks the config, then restarts the service if it runs.
A restart of Zeal restarts every node it runs, as they are its children. The config,
`secrets.env` and an override (`systemctl edit zeal-headless`) stay. A Zeal that moves
`launcher.json` to a newer schema first keeps the old file as `/var/lib/zeal/launcher.json.v<N>`,
`N` its schema version: to go back, stop the service, put that copy back as `launcher.json`, and
upgrade from the older release's folder. By hand:

```sh
sudo install -m 755 zeal-headless /usr/local/bin/      # not cp: a running binary refuses writes
sudo install -m 644 zeal-headless.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo -u zeal env STATE_DIRECTORY=/var/lib/zeal /usr/local/bin/zeal-headless check --config /etc/zeal/headless.toml
sudo systemctl try-restart zeal-headless
```

### Uninstall

```sh
sudo ./install-headless.sh uninstall            # keeps /etc/zeal and the zeal user
sudo ./install-headless.sh uninstall --purge    # removes them too
```

It stops and disables the service and removes the unit, its override folder and the binary.
It never deletes `/var/lib/zeal`: it holds every node's chain data, hundreds of GB on Mainnet,
and `launcher.json`, which holds the config's webhook URLs. Delete it by hand once you no longer
want them ([UNINSTALL.md](UNINSTALL.md#zeal-headless)). By hand:

```sh
sudo systemctl disable --now zeal-headless
sudo rm -f /etc/systemd/system/zeal-headless.service
sudo rm -rf /etc/systemd/system/zeal-headless.service.d
sudo systemctl daemon-reload
sudo rm -f /usr/local/bin/zeal-headless
sudo rm -r /etc/zeal && sudo userdel zeal      # --purge
sudo rm -r /var/lib/zeal                       # the chain data: only if you mean it
```

### The unit

- **Notify.** `Type=notify`: `READY=1` once the nodes were started, `WATCHDOG=1` at each tick
  of the alerts (every 10 s) against `WatchdogSec=180`, and `STOPPING=1` when the stop begins,
  each a datagram to `$NOTIFY_SOCKET` (a path, or an abstract name after `@`).
- **Check.** Outside the unit `$STATE_DIRECTORY` is not set, so a `check` run by hand reads
  the `launcher.json` of the file's `data_dir`, else of `~/.local/share/zeal-headless`: give it
  the unit's folder, as above, unless the file sets `data_dir`.
- **Reload.** `ExecReload` sends SIGHUP, then runs `check`, so `systemctl reload` fails on a
  file `check` refuses. The SIGHUP comes first so that the tokens still apply from a file whose
  nodes are refused ([WEB.md](WEB.md#tokens)); a file that cannot be read changes nothing.
- **Stop.** `KillMode=mixed` sends SIGTERM to Zeal only, which stops its nodes.
  `TimeoutStopSec` must cover the website's drain, their stop and the history's and the
  outbox's: `check` prints the least value, from the longest stop grace among the nodes (110 s
  with the default grace and the website on, 100 s without it); the unit has 130. A node whose
  grace is raised, on the website or in `launcher.json`, needs a longer `TimeoutStopSec`: run
  `check` again and raise it in an override (`systemctl edit zeal-headless`).
- **Restarts.** `Restart=on-failure`, except after exit 2 and 3, which a restart cannot mend.
  Each restart of Zeal restarts its nodes, which are its children.
- `ProtectHome` is not set, so that a node program picked by path (`program = { file = ... }`)
  may live under `/home` when its folders let `zeal` read it. Most homes are mode 0750 or 0700,
  which `zeal` cannot enter anyway: put such a binary in `/opt` instead.
