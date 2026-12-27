# Development

How to build, run and test Zeal. For how the pieces fit, read
[ARCHITECTURE.md](ARCHITECTURE.md) first.

## Prerequisites

All platforms:

- [rustup](https://rustup.rs). The toolchain, `rustfmt`, `clippy` and the
  `wasm32-unknown-unknown` target come from [`rust-toolchain.toml`](../rust-toolchain.toml)
  and are installed on first use; do not override them.
- Trunk and the Tauri CLI:

  ```sh
  cargo install --locked trunk tauri-cli
  ```

  CI installs the versions pinned in
  [`.github/tool-versions.env`](../.github/tool-versions.env) from their release
  binaries, checked against recorded sha256 hashes; `tauri-cli` must match the minor
  version of the `tauri` crate. See [Bumping the pinned tools](#bumping-the-pinned-tools).
- `cargo install --locked cargo-deny` to run the license and advisory checks locally.
- `cargo install --locked cargo-nextest` to run the tests as CI does
  ([Running the tests](#running-the-tests)).

No Node, npm or pnpm is needed.

### Linux (Debian, Ubuntu)

The packages CI installs, from `LINUX_PACKAGES` in
[`.github/tool-versions.env`](../.github/tool-versions.env): the WebKitGTK and tray
libraries Tauri builds against, `patchelf` for the AppImage bundler, `libfuse2` and `file`
to run and inspect an AppImage, and the build basics (`build-essential`, `pkg-config`,
`curl`, `git`, `jq`):

```sh
sudo apt-get install $(sed -n 's/^LINUX_PACKAGES=//p' .github/tool-versions.env)
```

CI builds the bundles in an `ubuntu:22.04` container, which is the oldest supported base.

### macOS

Xcode Command Line Tools (`xcode-select --install`).

### Windows

Visual Studio Build Tools with the "Desktop development with C++" workload, and the
WebView2 runtime (preinstalled on Windows 11). See Tauri's
[prerequisites](https://v2.tauri.app/start/prerequisites/) for details.

## Run the app

The Tauri build needs all three sidecar files for the host target triple:
`src-tauri/binaries/zeal-zebrad-<triple>`,
`zeal-zebrad-beta-<triple>` and `zeal-zebrad-nightly-<triple>` (with `.exe` on
Windows). This lets Stable, Beta and Nightly nodes run without downloading a
binary. Binaries are never committed.

- **Fake sidecars:** `scripts/dev-sidecar.sh` (Windows: `scripts/dev-sidecar.ps1`) builds
  `fake-zebrad` and copies it into the channel sidecar locations. It takes no arguments.
  Each copy reports its channel's pinned version, by its file name as bundled or as Tauri runs
  it (`zeal-zebrad-beta`, without the triple).
  fake-zebrad starts fast, needs no chain state, and can be scripted into failure modes
  with the `FAKE_ZEBRAD_MODE` environment variable (`ok`, `crash`, `config-error`,
  `eos-warn`, `eos-halt`, `port-in-use`, `db-locked`, `hang-on-signal`, `stderr-flood`,
  `non-utf8`), which it inherits from the launcher.
- **Real zebrads:** Stable uses [`ZEBRAD_VERSION`](../ZEBRAD_VERSION),
  [`ZEBRAD_COMMIT`](../ZEBRAD_COMMIT) and [`ZEBRAD_DATE`](../ZEBRAD_DATE). Stable and
  Beta are fetched on Linux with `scripts/fetch-zebrad-linux.sh` or built with
  `scripts/build-zebrad.sh` / `scripts/build-zebrad.ps1`; Nightly is built from its exact
  pinned commit. The `ZEBRAD_BETA_*` and `ZEBRAD_NIGHTLY_*` pins select the matching
  sidecar names; see [SIDECARS.md](SIDECARS.md). Install all three before a full Tauri
  build, even when exercising only one channel.

Then, from the repository root:

```sh
scripts/dev-sidecar.sh                    # once, and after changing fake-zebrad
cargo install --locked trunk tauri-cli    # once
cargo tauri dev
```

`cargo tauri dev` runs `trunk serve` in `ui/` (port 1420, see `build.devUrl` in
[`src-tauri/tauri.conf.json`](../src-tauri/tauri.conf.json)) and starts the app against
it, rebuilding on changes. Useful environment variables:

| Variable | Effect |
| --- | --- |
| `RUST_LOG` | Launcher log filter, default `info`. Debug builds also log to stderr. |
| `FAKE_ZEBRAD_MODE` | fake-zebrad's behaviour, see above. |
| `FAKE_ZEBRAD_BURN_MS`, `FAKE_ZEBRAD_ALLOC_MB`, `FAKE_ZEBRAD_WRITE_MB`, `FAKE_ZEBRAD_CHILD`, `FAKE_ZEBRAD_EXIT_AFTER_MS` | Give fake-zebrad's process tree a busy thread, held memory, written bytes or a child (`busy`, `session`, `short`, `late`), for the dashboard's Resources card on Linux, macOS and Windows, and end the run that long after start-up, once the burn and the write are done; the table at the top of [`fake-zebrad.rs`](../crates/launcher-core/src/bin/fake-zebrad.rs) says what each does. `RUST_LOG=info,launcher_core::resources=debug` logs each reading's time. |
| `FAKE_ZEBRAD_GETINFO_ERRORS='text'` | fake-zebrad's `getinfo` reports `text` in `errors`, logged 3 hours ago (`errorstimestamp`), the way zebrad reports its own last warning; the monitor carries it in `NodeStats.warning`. |
| `FAKE_ZEBRAD_NO_TIP_ANSWERS=N` | fake-zebrad answers its first `N` `getblockchaininfo` calls as zebrad does before its state has a block (height 0, estimated height 0), and meanwhile dates its end of support from its highest checkpoint, as a new node does in its first moments. |
| `FAKE_ZEBRAD_ESTIMATED_HEIGHT=N` | fake-zebrad's `getblockchaininfo` gives the estimated height `N` (default 2,510,000, 10,000 blocks above its tip, close enough for the monitor to date its end of support) and the tip's share of it as the verification progress. `3000000` plays a node far behind, as in a first sync, which gets no end-of-support date. |
| `FAKE_ZEBRAD_READY_AT_MS=N` | fake-zebrad's health endpoint (served on `health.listen_addr`) answers `/ready` with 503 until `N` ms after start-up (and its tip is at the chain's `ready_at`), then 200, as a syncing zebrad does until it reaches the tip; the monitor carries it in `NodeStats.ready`. |
| `FAKE_ZEBRAD_CHAIN="start=H,rate=B/s,headers_ahead=K,stall_at=H,fork_at=H,fork_seed=N,ready_at=H"` | Scripts fake-zebrad's chain: a tip that starts at `start` and moves `rate` blocks a second, stopping at `stall_at`; `headers` and `estimatedheight` `headers_ahead` above it; above `fork_at` blocks of the seed's own, so fakes on different `fork_seed`s split there; `/ready` from `ready_at`; and `connections=N` for `getinfo`. For the perf prober ([PERF.md](PERF.md)): `epoch_ms=T` counts the tip from that Unix time in ms instead of start-up, so fakes share one schedule; `lag_ms=L` shows each block that much later, and `jitter_ms=J` up to that much more, per height; `skip=K` shows every `K`th height only through its child; `sizes=S/S/...` gives `getblock`'s sizes in turn by height. `getblockhash`, `getblockchaininfo`, `getinfo`, `getbestblockheightandhash` (its hash as zebrad's 32 numbers in internal order) and `getblock <hash> 1` follow it. Defaults and details are in the table at the top of [`fake-zebrad.rs`](../crates/launcher-core/src/bin/fake-zebrad.rs). |
| `FAKE_ZEBRAD_CONTROL=<file>` | A file of the same entries, by commas or lines, that fake-zebrad reads again at each call that needs the chain, over `FAKE_ZEBRAD_CHAIN`'s, so a test can split, heal or stall a chain while it runs (`tests/fake_chain.rs`). A file over 4,096 bytes, one that cannot be read or a wrong entry fails those calls with `-32000`, and `/ready` with 500. |
| `FAKE_ZEBRAD_SLOW_METHOD=<method>:<ms>`, `FAKE_ZEBRAD_FAIL_METHOD=<method>` | fake-zebrad answers every call of that RPC method that much later, or fails it with the JSON-RPC error `-32000` (`FAKE_ZEBRAD_FAIL_CODE=<code>` picks another), after the first `FAKE_ZEBRAD_FAIL_AFTER=<n>` calls; several methods are separated by commas. A call is counted as it arrives. |
| `FAKE_ZEBRAD_RPC_DELAY_MS=N`, `FAKE_ZEBRAD_GETBLOCK_DELAY_MS=N` | fake-zebrad answers every counted RPC call `N` ms later, and `getblock` `N` ms more, for the perf prober's round trips ([PERF.md](PERF.md)). `fakegetcallcounts` counts `getbestblockheightandhash` and `getblock` too. |
| `FAKE_ZEBRAD_PEERS=<file>` | fake-zebrad's peers, from a JSON file it reads again at each request: `getpeerinfo`'s list, the address book `getnodeaddresses` lists with and without `verbose`, a switch that makes the method refuse `verbose` (`-8`), ignore it or be absent, and the `candidate_set_*` and `zakura_p2p_conn_active` gauges on `/metrics`. Without it fake-zebrad has no `getnodeaddresses`, as zebrad 7.3.0; as Zakura it never has. The keys are in the table at the top of [`fake-zebrad.rs`](../crates/launcher-core/src/bin/fake-zebrad.rs); `tests/peers.rs` writes such files. |

The launcher keeps its files in the per-user directories for the identifier
`org.zfnd.zeal` (`zebrad.toml` and `launcher.json` in the config directory,
the chain state, pidfile and RPC cookie in the local data directory, `launcher.*.log`
and `zebrad.log` in the log directory). Those are the first node's; a node added later
keeps its `zebrad.toml`, pidfile, cookie, `zebrad.log` and default chain state in
`nodes/<id>` in the local data directory. The `open_path` command opens them.

On Linux, if the window is blank, see [TROUBLESHOOTING.md](TROUBLESHOOTING.md).

To see dashboards in the Grafana tab, start the stack in [GRAFANA.md](GRAFANA.md). Without
Tauri, `trunk serve` in `ui/` shows the UI against a mock backend at http://localhost:1420.
The mock starts zebrad on load; query flags such as `?firstrun`, `?stale`, `?eos=halt` or
`?update=available` put it into other states (`?running` is a first-run flag: zebrad is
already running and Start fails), and `?stalled`, `?nopeers`, `?rpcfail` and `?crashloop`
put the dashboard's verdict into its warning states. `?herd` runs several nodes, including a
Nightly Zebra on Testnet, so the network and channel warnings appear together. The add-node
dialog demonstrates Stable, and Beta and Nightly available or unavailable as their pins make
them (`?beta=unavailable` turns Beta off whatever its pin), and every channel's Book, Config
and Changes docs are demoable without Tauri or network access. The table at
the top of [ui/src/mock.rs](../ui/src/mock.rs) lists every flag;
[ui/README.md](../ui/README.md#develop-in-a-browser-mock-mode) describes the states.

### Release build

`cargo tauri build` runs `trunk build --release` in `ui/` first (the `beforeBuildCommand`
in `tauri.conf.json`) and embeds the resulting `ui/dist`, so one command builds the app
and its bundles. Without the updater key, skip the updater artifacts:

```sh
cargo tauri build --debug --config '{"bundle":{"createUpdaterArtifacts":false}}'
```

To build the frontend alone, run `trunk build --release` in `ui/`.

`tauri.conf.json` sets `bundle.createUpdaterArtifacts`, which needs
`TAURI_SIGNING_PRIVATE_KEY`; only the release workflow has it.

To try the updater against your own `latest.json`, run a debug build with
`LAUNCHER_UPDATE_ENDPOINT=http://127.0.0.1:8000/latest.json` (debug builds only;
release builds ignore it). Updates install only from a bundle (AppImage, NSIS, macOS
app), not from `cargo tauri dev`. The steps are in
[RELEASING.md](RELEASING.md#update-rehearsal).

Plain `cargo build`/`cargo clippy` of the app (no `custom-protocol` feature) do not
embed the frontend and work without `ui/dist`, which is what CI relies on.

## Offline node documentation

The Docs tab has Book, Config and Changes sections for the selected node's
channel. In Tauri, `get_node_docs(node)` returns their local HTML resource
paths and the UI displays them in a sandboxed asset iframe, following the
application's light or dark theme. Reading documentation makes no remote
network request. Every generated book, Config and Changes page and every
fallback has a per-document Content Security Policy (CSP). It permits mdBook's
local and inline styles/scripts, `self`/`data:` images, and local search
connections to `self`; remote origins, frames, objects, media, workers, forms
and base URIs are denied. External hyperlinks remain available.

The resource layout is:

```text
src-tauri/resources/zebra-docs/<stable|beta|nightly>/
  book/index.html
  config.html
  changes.html
```

Small fallback files support local development. Bundle and release builds use
the `zebra-docs` CI artifact instead: its contents are generated by
`zebrad-docs.yml` from the exact commits in the Stable, Beta and Nightly root
pins, after all three sidecar builds succeed. Do not edit generated release
documentation by hand or substitute documentation from another Zebra commit.
The browser mock returns illustrative paths and provides the same three
sections without requiring Tauri resources.

## Quality gate

CI ([`.github/workflows/ci.yml`](../.github/workflows/ci.yml)) runs these on every PR;
run them before pushing:

```sh
cargo fmt --all --check
RUSTFLAGS="-D warnings" cargo clippy --workspace --all-targets --locked
cargo nextest run --workspace --locked
cargo test --workspace --locked --doc   # nextest runs no doctests
cargo deny check
scripts/check-versions.sh
RUSTFLAGS="-D warnings" cargo clippy -p ui --target wasm32-unknown-unknown --locked
(cd ui && trunk build --release)
[ "$(gzip -9 < ui/dist/*.wasm | wc -c)" -le "$(cat ui/wasm-budget)" ]   # the wasm budget, below
! git grep -nE 'inner_html|outer_html|insert_adjacent_html|js_sys::eval|Function::new|document\(\)\.write' -- ui/src   # no HTML from strings (docs/WEB.md)
shellcheck scripts/*.sh docs/observability/*.sh && actionlint   # CI pins their versions
```

Run `scripts/dev-sidecar.sh` first: the app crate's build script fails without the
three channel sidecar files. On Linux the app also needs the WebKitGTK packages listed
above; without them, check everything else with `--exclude zeal`, and the app with
[`scripts/check-windows.sh`](../scripts/check-windows.sh), which type-checks it and
all of `launcher-core`'s targets, tests included, for Windows
(`cargo clippy -p zeal -p launcher-core --target x86_64-pc-windows-msvc --all-targets`).
Tauri's Windows backend needs no system libraries to type-check; the script installs the
target, creates the placeholder sidecar files the build script wants, and provides the
stub C compiler and archiver that the `ring`, `embed-resource` and `vswhom-sys` build
scripts ask for on a non-Windows host. Run it whenever you touch `cfg(windows)` code.

Windows and macOS CI run clippy and tests too, so `cfg(windows)` and
`cfg(target_os = "macos")` code is checked; when you change it, run
`scripts/check-windows.sh` or clippy for that target, or rely on CI.

CI splits these checks into jobs that run in parallel:

| Job | Runs |
|---|---|
| `lint-test` | version pins, fmt, the HTML-from-strings check, clippy, the Linux tests (nextest) and doctests |
| `ui-wasm` | clippy for wasm32, `trunk build --release`, the wasm budget, and a `zeal-headless` build that embeds `ui/dist` |
| `test-os` | clippy and the tests on macOS and Windows |
| `real-zebrad` | the contract tests against the pinned zebrad, when they apply |
| `deny`, `lint-scripts` | `cargo deny`, shellcheck and actionlint |

No job reads another's output: `ui-wasm` builds its own `ui/dist`, and nothing in
`lint-test` needs it, so the UI build no longer waits for the Linux tests.

Two CI settings keep its builds smaller than local ones:

- CI builds with `CARGO_PROFILE_DEV_DEBUG=line-tables-only`. Panics and backtraces
  keep file and line, but the test binaries lose the rest of their DWARF: the
  `alerts` test binary shrinks from about 270 MB to about 90 MB. `Cargo.toml` leaves
  the dev profile alone, so local builds keep full debuginfo for a debugger. To build
  as CI does, set the same variable locally.
- The Rust cache (`Swatinem/rust-cache`) is saved only from `main`
  (`save-if`). Pull requests restore `main`'s cache and save none, so they no longer
  evict each other under the repository's 10 GB cache limit. A PR that changes
  `Cargo.lock` builds its new dependencies from scratch until it merges.

Tests in `launcher-core` drive the `fake-zebrad` binary (`CARGO_BIN_EXE_fake-zebrad`)
and put a timeout on every await, so a hang fails the test instead of stalling CI.

### Running the tests

[cargo-nextest](https://nexte.st/) runs the tests, in CI and locally
(`cargo install cargo-nextest --locked`). It runs each test in its own process, so no
test sees another's statics, and a test that hangs or crashes takes no other test
with it. It runs no doctests: `cargo test --doc` runs them after. To run one test:

```sh
cargo nextest run -p launcher-core --test alerts <name>
```

[`.config/nextest.toml`](../.config/nextest.toml) sets:

- `retries = 0`: a flaky test fails the run, rather than passing on a rerun and
  staying flaky. Fix the test (wait on what it observes, not on a time window) rather
  than adding a retry or a longer timeout.
- a slow-test report at 30 s, and a stop at 3 minutes.
- two test groups. `fake-heavy` (all CPUs but one) holds the binaries whose tests
  each start several `fake-zebrad` processes and wait on them: `launcher-core`'s
  `alerts`, `footprint`, `registry` and `supervisor`, and `zeal-headless`'s `headless`.
  On a small runner one test slot always stays free for the light tests while these
  wait on their fakes. A smaller fixed cap makes these tests the whole run's critical
  path: together they take about 750 s.
  `perf` (one at a time) holds `alerts_perf`, whose tests probe the fakes over seconds,
  which other perf tests' fakes would disturb. Its one test that asserts timing figures
  (`perf_figures_compare_the_synced_nodes_with_the_baseline`: a lag mean, a `getblock`
  ratio) takes every test slot (`threads-required = "num-test-threads"`), so no test runs
  beside it, as under `cargo test`, which runs one binary at a time: on a 3-CPU runner the
  fake-heavy tests' fakes would skew its figures.
- a `ci` profile: it runs every test after a failure, and writes
  `target/nextest/ci/junit.xml`, which CI uploads.

Three hazards to keep out of tests:

- A sleep before an assertion, or before a test moves a clock. Wait on what the actor
  publishes instead: a status, a history line, a view or a counter. To check that a jump
  of the supervisor's clock changed nothing, make one round trip to its actor first
  (`due_timers_handled` in `tests/supervisor.rs`). Before moving the crawl's clock
  (`ahead`), wait until the crawl has taken in the connection's end or the announcement
  (`P2pCounters::ended` and `announced`).

- A paused clock (`start_paused = true`) over a real socket. The clock jumps to the next
  timer whenever the runtime waits, so a socket's bytes still in flight can arrive after a
  timeout fired. Serve an in-memory stream instead (`tokio::io::duplex`, with
  `http::serve_connection` for the HTTP server), or a URL scheme the client refuses at once
  (`zeal-test://nowhere`) for a fetch that must fail.
- A port bound and freed to get one nobody listens on: another test can bind it meanwhile.
  Use `127.0.0.1:1`, which no test can bind without root. For ports a node or a server
  will listen on, use `free_ports` from
  [`crates/launcher-core/tests/support/ports.rs`](../crates/launcher-core/tests/support/ports.rs).
  Each test binary reserves a block of ports below every system's ephemeral range and
  hands out only those, and it probes each port as a node's P2P port is probed, on every
  address (macOS refuses a bind of a loopback address another socket holds).
  launcher-core's binaries get it through `support/helpers.rs`, and `zeal-headless`'s
  `headless` tests include the same file with `#[path]`, so binaries of both crates that
  run at once never hand out the same port.

The `ui` crate's tests run natively, where there is no page: the backend is always the
mock (`backend::get`), and anything that touches JavaScript panics, the mock's commands
included (their payloads take a `serde_wasm_bindgen` round trip), as do `clock::now`,
`clock::sleep` and Leptos's `set_timeout`. So:

- A function with a website-only branch takes the branch as an argument, and its caller
  passes `backend::is_web()` (`app::reuse_plan`), so a test can take both branches.
- A function that needs the clock or the backend takes them as arguments (`now`, a
  `fetch` closure), as `AppState::apply_nodes_at` does.
- Effects run on `app::tests::test_tasks` and `run_tasks`, an executor each test thread
  keeps for itself; dispose of an `Owner` (or a `NodeState`) between runs to check what
  outlives it.

An `on:` handler's body inside a component is out of reach of these tests: the component
needs a page to build. Read what an `async` handler needs from a node's state before its
first await, as the Zeal settings and node Settings handlers do: a poll can dispose of the
node's state meanwhile, and reading it then aborts the UI.

A local run without the WebKitGTK packages excludes the `zeal` crate
(`--exclude zeal`, above), so the app crate's tests then run only in CI. So
decisions the app makes live in `launcher-core` when they can, as plain functions its
Tauri handlers only carry out: how the event loop's exit requests and end, and closing
the window, map to actions is in `launcher_core::exit` (`on_exit_request`,
`after_shutdown`, `close_hides`), and its tests run in the local gate.

### The wasm budget

After `trunk build --release`, CI fails when the UI's `.wasm` in `ui/dist`, compressed
with `gzip -9`, is larger than the byte count in [`ui/wasm-budget`](../ui/wasm-budget).
The step prints the size. The budget was set at M6 to the size measured then, plus 3 %.
Only a PR that means to grow the UI raises it, to its new size (as CI prints it) plus 3 %,
and says why in its description. Any other PR that fails the check shrinks its change
instead.

## No mutexes

Rust code in this repository uses no locks. [`clippy.toml`](../clippy.toml) bans
`std::sync::Mutex`, `std::sync::RwLock`, `tokio::sync::Mutex`, `tokio::sync::RwLock`,
`futures::lock::Mutex` and the `parking_lot` equivalents, and the workspace denies
`clippy::disallowed_types`.

Use instead:

- an actor task that owns the state and receives commands on an `mpsc` channel,
  replying through `oneshot`;
- `tokio::sync::watch` to publish the latest value;
- `tokio::sync::broadcast` for streams with several subscribers;
- atomics for flags and counters;
- `tokio::sync::Semaphore` to reserve a slot.

## Bumping the pinned tools

Dependabot bumps the crates (the `tauri` and `wasm` groups in
[`.github/dependabot.yml`](../.github/dependabot.yml)) but not the CLI tools CI downloads:
tauri-cli, trunk, wasm-bindgen and wasm-opt (binaryen), the linters shellcheck and
actionlint, and protoc for the zebrad source builds, pinned with a sha256 per platform in
[`.github/tool-versions.env`](../.github/tool-versions.env). A Dependabot PR
that moves the `wasm-bindgen` crate fails `scripts/check-versions.sh` until
`WASM_BINDGEN_VERSION` follows it, and a `tauri` minor bump needs a matching tauri-cli.
Refresh a pin with
[`scripts/refresh-tool-pins.sh`](../scripts/refresh-tool-pins.sh):

```sh
scripts/refresh-tool-pins.sh wasm-bindgen 0.2.130          # dry run: prints the new lines
scripts/refresh-tool-pins.sh --write wasm-bindgen 0.2.130  # rewrites the version and hashes
```

It takes `wasm-bindgen`, `binaryen`, `tauri-cli`, `trunk`, `shellcheck`, `actionlint` or `protoc`
and a version, downloads the release asset for every platform the file already pins,
hashes it, and, with `gh`
installed, checks each hash against the `digest` GitHub reports for the asset; it writes
nothing unless every platform downloaded and matched. Then update the comments above the
lines (the date the hashes were computed, notes such as trunk's default wasm-opt
version) and run `scripts/check-versions.sh`.

## Icons

The application icons in `src-tauri/icons/` are generated, never edited by hand. The source
is `src-tauri/icons/source/zebra-icon.png`; [`scripts/make-icons.py`](../scripts/make-icons.py)
composes the 1024 px icon, runs `cargo tauri icon` for the PNG set and rewrites `icon.ico`
and `icon.icns` with a simplified variant for the tiny sizes (the details are in
[`src-tauri/icons/README.md`](../src-tauri/icons/README.md)). It needs the pinned tauri-cli
and Pillow, pinned in [`scripts/requirements-icons.txt`](../scripts/requirements-icons.txt):

```sh
python3 -m pip install -r scripts/requirements-icons.txt   # in a virtualenv if you prefer
python3 -P scripts/make-icons.py
```

Run it after changing the source image or the script, and commit the result. `64x64.png`
is also the header icon of the UI (`ui/index.html` copies it into the bundle).

## UI screenshots

The repository has no screenshot tooling. For a reproducible capture, serve the mock and
use any Chrome or Chromium in headless mode; `--virtual-time-budget` lets the wasm load
before the capture:

```sh
(cd ui && trunk serve)                       # http://localhost:1420
chromium --headless=new --window-size=1280,900 --virtual-time-budget=5000 \
  --screenshot=dashboard.png 'http://localhost:1420/?running'
```

The query flags in [ui/README.md](../ui/README.md#develop-in-a-browser-mock-mode) select
the state to capture (`?firstrun`, `?stale`, `?eos=halt`, `?update=ready`, `?stalled`,
`?crashloop`, ...). The mock's appearance follows the browser's `prefers-color-scheme`;
choose Light or Dark in Zeal settings first, or emulate the media feature through the DevTools
protocol, to capture a specific theme.

## Log fixtures

`crates/launcher-core/tests/fixtures/` holds stdout and stderr captured from a real
zebrad. The parser and classifier tests pin the exact lines the supervisor depends on.
[`crates/launcher-core/tests/fixtures/README.md`](../crates/launcher-core/tests/fixtures/README.md)
lists how each file was produced.

Re-capture them when the pinned zebrad changes its log wording, normally as part of a
`ZEBRAD_VERSION` bump:

1. Get the new zebrad (release build with `default-release-binaries`).
2. Repeat each capture listed in the fixtures README (regtest start and `SIGTERM` after
   20 s, a bad config key, a missing config, a second instance on the same state, a
   metrics port already bound, `zebrad generate -o`).
3. Replace absolute paths with `<DATA_DIR>`, and rename the files for the new version.
4. Update the README (version, git commit, date, exit codes) and the test paths in
   `crates/launcher-core/tests/log_fixtures.rs`.
5. Run `cargo test -p launcher-core`. A failing classifier test means zebrad changed a
   line the supervisor relies on: update the classifier and `fake-zebrad` together.

## Real-zebrad contract tests

`crates/launcher-core/tests/real_zebrad.rs` runs a real zebrad through the supervisor
on Regtest, with every listener on loopback and all state in a temporary directory. It
checks the startup events in order, the reported RPC and metrics addresses, the RPC
cookie file, a clean `SIGTERM` stop with zebrad's shutdown lines, that a second zebrad
on the same state fails as `DbLocked` and is not retried, that a light wallet endpoint
(`rpc.lightwalletd_listen_addr`, set by hand) on a taken port fails as `PortInUse`, and that
perf reads what zebrad answers: zebrad mines on Regtest (`generate`) while a prober asks it,
and each block's sighting must carry the hash `getblockhash` gives for its height, from
`getbestblockheightandhash`'s 32 numbers, and `getblock`'s size, count and parent
([PERF.md](PERF.md#the-prober)).

The tests are skipped (they pass after printing a note) unless `ZEBRAD_BIN` names a
zebrad binary, so `cargo test` needs no zebrad and no network. Run them locally against
the zebrad you are about to pin:

```sh
ZEBRAD_BIN=/path/to/zebrad cargo test -p launcher-core --test real_zebrad -- --include-ignored --nocapture
```

They take a few seconds. On failure they print zebrad's whole output. Run them on every
`ZEBRAD_VERSION` bump, next to re-capturing the [log fixtures](#log-fixtures). CI runs
them too (the `real-zebrad` job of `ci.yml`): on every push to `main`, and on pull
requests that change `ZEBRAD_VERSION`, `ZEBRAD_COMMIT`, `real_zebrad.rs` itself, or the
readers of perf's answers (`rpc.rs`, `perf.rs`), with the release binary
fetched and verified by `scripts/fetch-zebrad-linux.sh`. Other pull requests skip them,
so plain `cargo test` still needs no zebrad.

## Live release verification

`crates/launcher-core/tests/releases_live.rs` lists Zebra's and Zakura's releases on GitHub,
takes the newest of each in Zeal's window (`releases::window`: a `vX.Y.Z` tag, not a
prerelease, published in the last 120 days), and has the releases task download and verify
it as Zeal does: Zebra's checksums with the Sigstore root built into Zeal, Zakura's with its
pinned minisign key, then the archive's checksum, the unpacked program and its `--version`.
Zeal fails closed when Sigstore rotates its root or Zakura its key, so this test is how the
team learns, before users do, that a Zeal release with the new root or key is due.

It is ignored by default, as it needs the network and downloads about 100 MB. Run it by hand
(about 15 s on a fast connection, once built):

```sh
cargo test -p launcher-core --test releases_live -- --ignored --nocapture
```

`GITHUB_TOKEN`, when set, authenticates its listing. CI runs it weekly and on dispatch
([`.github/workflows/releases-verify.yml`](../.github/workflows/releases-verify.yml)); a failed
weekly run opens an issue labelled `release-blocker` "Release verification failed", or comments
on the open one. A release the test prints as `Rejected` failed verification; `Failed` is a
network error, worth a re-run first.

Without the network, `crates/launcher-core/tests/releases.rs` runs Zebra's real v7.3.0
`SHA256SUMS` and Sigstore bundle (`tests/fixtures/releases/zebra-v7.3.0`) through the releases
task from a local server: the signature verifies and a wrong archive is rejected for good, a
bundle over 64 KiB fails before the archive is asked for, and a clock-skew error stays a
`Failed` with a retry time, never a rejection. The unit tests in `releases/verify.rs` cover the
Fulcio CI claims (runner, repository and owner IDs, commit digest) one refusal at a time.

## Footprint

`crates/launcher-core/tests/footprint.rs` measures what Zeal's backend costs while it runs
four fake zebrads on Mainnet (`ZEAL_FOOTPRINT_FAKES` sets how many), wired the way the app
wires them: the registry with production intervals, the computer's sampler, the history
recorder, the herd, PeerWatch with GeoIP, the crawler and Origins as `p2p::start` starts them
(crawling off, as by default), the Alerts task, and a model of
`src-tauri/src/bridge.rs` and of the UI's calls to it, which serializes every event and log
batch the bridge would send (each node's status, a tick every 5 s with what changed of the
nodes' statistics, details, RPC problems, metrics, resources and log counts, the computer's
and Zeal's own row, the herd at most once a second per network, the node list, and the log of
the one node the UI shows, the first node's Dashboard). It also asks what that Dashboard asks
while it is shown, and counts each reply as what the command sends back: the node's peer list
(`get_node_peers`, which PeerWatch answers) every 60 s, and its series of the stored
history with the computer's (`get_series`, one call for each of the seven series the
Dashboard draws, over the last hour, then only the rows since the last answer) every 30 s.
Beside it, though the app shows one page at a time, it asks what a shown Peers page asks for
Mainnet's address books: `get_peers` with `set: book` every 60 s, and again every 5 s, six
times at most, while a book is still to come. The pages start asking once every node runs, as
the UI's do. Each fake serves the harness's peers file (`FAKE_ZEBRAD_PEERS`): eight peers for
`getpeerinfo`, and an address book of 5,000 entries, about 1 MB, for `getnodeaddresses`.
The ticks, the herd's throttle and the log batches run the app's own `emit_every` and
`Visibility` (`crates/launcher-core/src/tick.rs`), `throttle` and `pump_logs`
(`crates/launcher-core/src/stream.rs`), so a change to them shows in the figures. The window
is shown for the first half of the measured time; then the model does what the UI does when
its page is hidden (`set_ui_visible(false)`, `unsubscribe_logs`, and the pages'
intervals cleared; asks already out finish in the shown half), and the second half is
measured hidden. The test process stands in for Zeal: the figures are its own, and the fakes
are its children. Linux only.

It is ignored by default. Run it in release, with nothing else building:

```sh
ZEAL_FOOTPRINT_SECS=600 ZEAL_FOOTPRINT_OUT=footprint.md \
  cargo test --release -p launcher-core --test footprint -- --ignored --nocapture
```

Once every node runs and has answered a poll, it waits 15 s, measures for
`ZEAL_FOOTPRINT_SECS` seconds, stops the nodes and prints markdown tables. Each snapshot waits
for the hub's next publication of Zeal's own row (at most 5 s), so a window is up to 5 s
longer than asked, and its shown half ends with the moments it waits after the hide.

| Figure | Source |
|---|---|
| CPU seconds and % of a core over the window, shown and hidden; peak and final RSS; threads | `/proc/self/stat`, `/proc/self/status` |
| Storage written (net of cancelled writes), `wchar` and write syscalls per minute: all of them, the log files', and the rest (sockets, pipes, the runtime's eventfd wakeups) | `/proc/self/io`; the log files' from `/proc/self/task/<tid>/io` of each `zebrad-log-writer` thread |
| Storage written by the history and by the node log writers: the pages each dirtied, a page counting again each time an append dirties it after it was written back | `write_bytes` of `/proc/self/task/<tid>/io` of the `zeal-recorder` thread and of each `zebrad-log-writer` thread |
| History files: growth per minute, and the bytes of a row, on average and in the largest series, times the 10,224 rows a series stores a day. The Recorder appends every 5 minutes, so a window shorter than 10 minutes says little of the growth | the tier files (`10s-`, `1m-`, `10m-`) in every series' folder |
| Requests per minute to each fake: per method (`getblock` among them, which stays 0 with crawling off: only Origins asks it), `GET /metrics`, `GET /ready`, refused for the cookie, unknown; in all, while shown and while hidden | each fake's `fakegetcallcounts` |
| Events, replies to the pages' asks and log batches sent to the UI, by kind, a minute and in KB a minute, shown and hidden; log lines delivered while shown | the bridge model |
| `/proc` read time per 5 s | the ResourceHub's "read the nodes' process trees" debug events, one per `Reader::trees` call (one scan for every node) |
| Load average at the start and the end | `/proc/loadavg` |

Then a table of checks, each `met` or `missed`. They depend only on Zeal's cadence, not on the
host:

| Check | Limit |
|---|---|
| Requests to each fake, in each half | ≤12 a minute, syncing or synced, the node on screen included, and 0.2 more while shown for the book view's `getnodeaddresses`, plus one of each scheduled kind (tip, `getinfo`, `getmempoolinfo`, end of support, `/metrics`, `/ready`, `getpeerinfo`, and `getnodeaddresses` while shown) for the half's edges. Each half on its own, so the hidden half does not dilute what the node on screen gets |
| `getpeerinfo` | ≤1 a minute to each fake over the window (PeerWatch's poll), plus one for the edge: the Dashboard's peer list asks the node nothing |
| `getnodeaddresses` | ≤1 per 5 minutes of the shown half to each fake, plus one, counted over the whole window: PeerWatch fetches a book at most once per 5 minutes while a book view asks, and never while none does. And ≤1 in the hidden half: the fetch that was due at the hide finishing |
| Ticks while shown | ≤12 a minute (one per 5 s), plus one for the edge and one per phase change |
| Ticks, herd events, log batches and replies to the pages' asks while hidden | none; statuses and the node list still go out |
| Write syscalls to each node's log file | ≤1 a second, plus one per 64 KiB written and one for the edge |
| Zeal's row (`HubHandle::zeal`): CPU and bytes written over the window | within 10 % of `getrusage(RUSAGE_SELF)` read right after the row: `ru_utime + ru_stime`, `ru_oublock × 512`; plus two clock ticks of CPU, as the row's `utime` and `stime` are each cut to a whole tick, and 64 KiB written, a log file's buffer whose pages may be dirtied between the two reads. Not memory: `ru_maxrss` keeps the peak of the image the test replaced at `exec` (cargo's) |

CPU and memory are reported, not checked: they depend on the host, and they are the launcher
core's part of Zeal only, since the test process loads no Tauri runtime, GTK, tray, updater or
webview. The backend's targets (≤0.3 % of a core, ≤60 MB) are judged on Zeal's row of the real
app, which on Linux counts the WebKitGTK helpers too.

| Variable | Effect |
|---|---|
| `ZEAL_FOOTPRINT_SECS` | The measured window in seconds (default 240), half shown and half hidden. A window under 4 minutes is not fair (below): its shown half holds one of the pages' 60 s asks, and the edge the `getpeerinfo` and `getnodeaddresses` checks allow would hide what an extra ask brings. |
| `ZEAL_FOOTPRINT_OUT` | Also appends the tables to this file, once the run has passed its fairness checks (below), even when it misses a target. A relative path is taken from the workspace root. |
| `ZEAL_FOOTPRINT_FAKES` | How many fake zebrads run (default 4, at least 1: the first is the node on screen). |
| `ZEAL_FOOTPRINT_ZEBRAD` | Adds a real zebrad, the binary at this path, on Testnet; it syncs into the test's folder. Its requests are not counted. |
| `FAKE_ZEBRAD_*` | Passed to the fakes, after their 50 ms heartbeat (20 log lines a second each): for example `FAKE_ZEBRAD_BURN_MS`, `FAKE_ZEBRAD_WRITE_MB` or another heartbeat. `FAKE_ZEBRAD_PEERS` replaces the harness's peers file (its keys are in fake-zebrad's doc). Such a file may give the fakes no whole book: with `verbose` set they gossip a set or have no method, and without `book` they stay waiting. So a run with one needs only two `get_peers` replies while shown, whatever they hold; for the book view's cost, give it a `book` and no `verbose`. |

The run fails, and appends nothing, when the window is not a fair measurement: a fake got no
`getblockchaininfo` or no `/metrics` request in it, the Dashboard got fewer than two
`get_node_peers` replies or no `get_series` reply while shown, the Peers page got fewer than
two reports with every fake's address book while shown (with a supplied `FAKE_ZEBRAD_PEERS`,
fewer than two reports), one of the pages' asks failed, a figure
is not finite, a payload did not serialize, or no `zebrad-log-writer` thread ran through the
whole window. Its tables are printed but are not evidence. A fair run that misses a check is
appended with the miss marked, then fails.

**Reading it.** The busy 50 ms heartbeat shows the log path at its worst: one node's 20 lines a
second reach the UI while shown, and each node's file still takes one write a second. A slow
heartbeat, for example `FAKE_ZEBRAD_HEARTBEAT_MS=10000`, leaves the nodes nearly silent: what
is left is Zeal's own cadence, and the write syscalls are then mostly the sockets' and the
wakeups'. A log batcher has no idle wakeups by construction: it polls its 100 ms deadline only
while a batch waits (`pump_logs`). The "Events and replies, log batches left out" row is what Zeal itself
sends the UI: the log batches' size is the shown node's logging, not Zeal's. Every node, the
one on screen included, gets about 12 requests a minute, `/ready` and PeerWatch's
`getpeerinfo` once a minute included (each fake has a health port). The book view's
`getnodeaddresses` comes every 5 to 6 minutes, as the page asks once a minute; the first falls
in the warm-up, so only a window of 12 minutes or more holds one in its shown half. The four fakes share one tip, 2,500,000 of an estimated 2,510,000, so the herd never
asks them for a block hash (`getblockhash` stays 0): the figures leave out the herd's probes
of nodes at different heights. Compare runs only on a quiet
machine; the load average shows what else ran. [ARCHITECTURE.md](ARCHITECTURE.md#footprint)
has the latest figures.

The nodes' folders are under `target/tmp`, on disk, so their log writes count as storage. The
webview is not measured: use `pidstat` on its processes on a Linux desktop or Windows.

What Network crawling asks of the nodes is checked by a short test in the same file,
`crawling_asks_one_getblock_per_block_within_the_bucket`, which runs with the others: two
synced fakes on Mainnet, fake peers at 127.x.0.1 and Origins. Off, nothing is dialed and no
fake gets a `getblock`. On, each block costs one `getblock`, however many connections
announce it, spread over the synced fakes, and their other requests keep to the budget above;
made-up hashes, their second calls 20 s later included, get no more than Origins' bucket
gives: 6 at once, then one every 10 s ([MAP.md](MAP.md#block-origins)). Until each has
ended, more blocks keep the bucket empty, so a second call that went around it would show.

## Observability stack

`docs/observability/` is a Prometheus and Grafana compose stack for manual testing and
for users. When `ZEBRAD_VERSION` changes, re-vendor Zebra's dashboards with
`docs/observability/sync-dashboards.sh`; see [GRAFANA.md](GRAFANA.md).
