# Security

> Partly a skeleton: the items marked TODO (signing identities, the key ceremony record,
> escrow, rotation, the disclosure address) are filled in when the first signed release
> is cut.

## Reporting a vulnerability

TODO: the Zcash Foundation's disclosure address and policy.

## Threat model summary

What the launcher protects:

- **The user's node.** zebrad's RPC and metrics bind to loopback only and RPC uses cookie
  authentication. The launcher refuses to save a config that changes this.
- **The webview.** Strict CSP (with `'wasm-unsafe-eval'` for the Leptos UI); capabilities
  list only the launcher's own commands and, of Tauri's core, listening to the backend's events
  (no window, menu, path or app permission); the Grafana iframe is limited to loopback URLs,
  sandboxed, and has no IPC access. Offline node documentation is shown in a separate
  sandboxed iframe over Tauri's local asset protocol, also without IPC access or a
  runtime network dependency. Every generated and fallback HTML document has its own CSP:
  only mdBook's local/inline assets, `self`/`data:` images and local search connections are
  allowed; remote origins, frames, objects, media, workers, forms and base URIs are denied.
- **What runs on the user's machine.** Installers, the app and all three bundled zebrad
  sidecars (Stable, Beta and Nightly) are signed on macOS and Windows; every release asset
  has a keyless cosign signature and a build provenance attestation; updates are verified
  with minisign before zebrad is stopped. CI checks every packaged sidecar's version and
  commit, and the post-update health gate checks each running node's base version and any
  reported commit hash against its own channel pin.
- **Programs the user picks.** A node may run a file the user picked (a Zebra build, a
  zakurad). Such a file is **unverified** (the add-node dialog, the tooltip of the "file" chip
  beside the node's name and the diagnostics report name it so) and runs with
  the user's rights: Zeal checks only that it is a regular executable for this computer that names
  itself as the node's kind when run with `--version` (within 5 s, its output read up to
  64 KiB, with `ZEBRA_*`, `ZAKURA_*` and `ZEAL_*` removed from its environment), so a wrong
  pick fails early. Picking a file trusts it; the check runs it once, as it is picked, and a
  file replaced at that path later runs unchecked ([MULTI-NODE.md](MULTI-NODE.md#picked-programs)).
- **Peers' addresses.** Peer IPs and user agents stay in Zeal's memory: they are never
  written to disk or to the logs. The website shows them to every signed-in session, viewers
  included, as the desktop does ([WEB.md](WEB.md#privacy-who-sees-what)). A node's full address
  book (`getnodeaddresses` with `verbose`), which lists past inbound peers and the addresses
  the node dialled, is read only while a book view shows it, on the desktop or on the website,
  a viewer's included ([WEB.md](WEB.md#privacy-who-sees-what)), and is dropped 10 minutes after
  the view last asked for it ([PEERS.md](PEERS.md#address-books)).
- **Webhook and heartbeat URLs.** They often carry a token, so Zeal treats them as secrets:
  they are never logged (a request's error is logged without its URL), the status document
  and the diagnostics report show only the first 8 hex digits of their sha256, and only the
  desktop's own settings return them: the website's `get_settings` blanks them, and its
  `set_settings` keeps the current ones whatever it is sent. They must be `http://` or `https://` and at most 2 KiB;
  no redirect is followed, and an answer's body is never read. Alerts' texts are built from
  typed values only, and no peer address enters them ([ALERTS.md](ALERTS.md#webhook)). On
  Linux and macOS `launcher.json`, which keeps them, is owner-only (mode 0600), and so are
  its temporary file and the copies Zeal keeps of it (`launcher.json.v<version>`,
  `launcher.json.corrupt`). A save of a `launcher.json` that gives other users any access
  (0644, as Zeal created it before) makes it 0600 and logs that once, with the file's path,
  never the URL; a stricter mode the user set (0400) is kept. A file system that does not keep
  file modes (FAT, exFAT, NTFS through ntfs-3g, SMB without Unix extensions), where
  `headless.toml` may put `data_dir`, leaves the file as readable as it was: Zeal reads the
  mode back after the change and then logs, once per start, that the file cannot be made
  owner-only. On Windows the file takes the access rules of the user's profile folder.
  `headless.toml` is the user's own file: Zeal never changes its mode.
- **The status server.** It serves the status document over plain HTTP with no
  authentication ([ALERTS.md](ALERTS.md#status-server)): on `127.0.0.1:9900` in
  `zeal-headless`, and on the desktop only at an address its settings give. An address beyond
  loopback is never a default: one set explicitly is served, with a warning in Zeal's log. On
  loopback it answers only a `Host` of `localhost` or a loopback IP (421 otherwise), so a web
  page that turns its name to 127.0.0.1 (DNS rebinding) cannot read it. It answers only `GET`
  of the document, which holds counts, node names and local paths, never a peer address, a URL
  or a token ([ALERTS.md](ALERTS.md#status-document)), and of `/healthz`. Each connection is bounded
  (16 at once, an 8 KiB head within 5 s, dropped once its client takes nothing for 30 s), and
  no client address is logged.
- **The website's sign-in** ([WEB.md](WEB.md)). `zeal-headless` serves the interface on
  `127.0.0.1:9901`, to be reached through an SSH tunnel or a reverse proxy that does TLS.
  - **Tokens** are 32 random bytes, made by `zeal-headless token` and shown once. `headless.toml`
    holds only their sha256 (no slow hash: they are not passwords, and a slow one would let
    anyone spend Zeal's CPU). A token signs in as the role of the key that holds its hash, never
    of its prefix. A reload with a new hash ends the sessions of the old one at once.
  - **An admin token is a shell as the `zeal` user.** It runs every command the desktop has:
    a node may run any file by its path, `check_program` runs any path with `--version`, and a
    config edit chooses where zebrad writes. Keep it like an SSH key; after a leak, rotate it and
    review what it may have left ([WEB.md](WEB.md#what-an-admin-token-can-do)). A viewer token
    reads what the desktop shows, peer IPs and logs included, and changes nothing.
  - **Sessions** are 32 random bytes, new at each sign-in, kept in memory under their sha256 and
    tied to the `Host` they signed in through, for 8 hours (admin) or 24 (viewer). The cookie is
    `HttpOnly` and `SameSite=Strict`: `__Host-zeal` and `Secure` through https, and
    `zeal-<port>` only through an http page of this computer. `Host` stops a browser, not a
    replay: browsers send a `localhost` cookie to every local port, and the proxy must refuse
    other `Host`s ([WEB.md](WEB.md#the-cookie)).
  - **No token in a URL**, ever: the token goes only in the sign-in's body, from a secure
    context. A sign-in or any other request that is not a `GET` needs `Origin` to be the page of
    its own `Host` (https, or http on loopback) and a JSON body, so another site cannot post to
    it. `X-Forwarded-*` is never read.
  - **Never logged:** tokens, cookies, session ids or their hashes, request bodies, a
    command's arguments and client addresses. The log names a session only as `s<n>` with its
    role, writes one line per admin write with the command and its node only, and counts failed
    sign-ins and refusals in one line a minute at most.
  - **Bounded:** a command's body is at most 16 KiB (64 KiB for a config) and must arrive within
    10 s; a role's reads run 4 at a time and the writes 16, each permit kept until its answer is
    written, and a request that waits 10 s for one gets 503.
- **The release pipeline.** Untrusted dependency code compiles in unprivileged jobs
  without secrets; bundling and signing run in the `release` environment (required
  reviewer, no restored caches); actions are pinned by SHA.

Out of scope: TODO: for example a compromised user account or OS, and Grafana
security (user-run).

TODO: table of assets, threats and mitigations.

## Untrusted input

Zeal bounds and checks what it reads from outside; an input that fails a check is rejected
whole.

| Input | Bound | Checks |
|---|---|---|
| The GeoIP database: DB-IP City Lite's download, its CSV decompressed, and the table Zeal builds from it ([`geo.rs`](../crates/launcher-core/src/geo.rs), [`geo/table.rs`](../crates/launcher-core/src/geo/table.rs), [MAP.md](MAP.md#geoip)) | The download: HTTPS only, with no redirect off it; ≤ 160 MiB, whether declared or sent; 60 s with no byte, and no limit on the whole, so a slow link that keeps sending finishes. Decompressed: ≤ 1.5 GiB and ≤ 16 M rows. A line is ≤ 1 KiB and read 1,025 bytes at most, so an overlong line is never held whole. ≤ 65,535 (1° cell, country) pairs | Nothing is signed: DB-IP's MD5 and SHA1 sums sit on the same site, so they add nothing over TLS. The gzip trailer's CRC32 and length are checked at the end of the file. Any failure rejects the file whole, deletes it, and keeps the table in use; the new table is built under another name, synced and renamed in, so no table is written over or replaced while it is open. Only the first 4 fields from the left and the last 2 from the right are read, so a city may hold commas. All IPv4 rows come first, then all IPv6 rows, each starting after the last one's end and ending at or after its start. Latitude and longitude are numbers within ±90° and ±180°. A country is 2 capital letters; `ZZ` (DB-IP's reserved ranges, all at 0°, 0°) is no place, never a dot at 0°, 0°. Both families and at least 200 countries are present. The table holds only this public data, and opening it checks its magic, format, month and exact length, every pair (a cell on the grid, 2 capitals) and the order of every 512th key. A lookup reads one block of at most 5 KB, and an address that is not public is never looked up: every range of the IANA special-purpose registries, multicast, and IPv6 outside 2000::/3 ([`net.rs`](../crates/launcher-core/src/net.rs)). Lookups run on this computer, so no IP is sent to DB-IP or anyone else |
| A P2P message from a Zcash node, read only while Network crawling is on ([`p2p/codec.rs`](../crates/launcher-core/src/p2p/codec.rs)) | The length is checked before the body is read: ≤ 1 KiB before the handshake, as Zebra's; then ≤ 64 KiB for `version` and `addr`, which are kept whole, and ≤ 2 MiB for any other command, which streams through SHA-256 and is dropped past a bounded prefix (an `inv` or `getdata`: its count and first 1,000 entries; a `ping` or `pong`: its 8 B nonce). A user agent is ≤ 256 B, an `addr` ≤ 1,000 entries; only the first 1,000 entries of an `inv` or `getdata` are parsed | The magic must be the network's, and the command ASCII padded with NUL. The checksum (the first 4 B of the body's SHA256d) is checked over the whole body before anything in it is parsed. A CompactSize must be in its shortest form, and a count times its entries' size must fit in the bytes left in the declared body, not only in the kept prefix; the arithmetic is checked. An IPv4-mapped address is read as IPv4, and an unspecified IP or port 0 as no address. An `inv` counts as a block announcement only with 1 or 2 block entries. A `notfound` answering a `getdata` lists its first 1,000 entries as they were sent. Any failure refuses the message; an error carries its kind only, and no `Debug` prints an IP or a user agent |
| `addr` answers and DNS seeds, while Network crawling is on ([`p2p/crawl.rs`](../crates/launcher-core/src/p2p/crawl.rs), [MAP.md](MAP.md#network-crawling)) | ≤ 1,000 entries per `addr` (the codec above); ≤ 32 new entries per /16 per answer; one entry per IPv4 address; ≤ 10,000 entries, where a new one replaces the oldest untried entry that never failed, or is not added; a reachable, failed or resting entry is never replaced | An entry is skipped when its address is not dialable ([`net.rs`](../crates/launcher-core/src/net.rs)) or is IPv6, when its port is not 8233 or 18233 (port 0 and the ports of ZClassic and Flux, which share Zcash's magic, among them), when its claimed last contact is over 3 h old, when its IP is on the table already or resting there after failures, and when an own node is connected to its IP or the last 2 remotes named it as this computer's. A claimed time in the future counts as now, and services are ignored. Only the own nodes' outbound peers may use another port, any but the other coins' |
| A P2P connection while Network crawling is on ([`p2p/conn.rs`](../crates/launcher-core/src/p2p/conn.rs), [MAP.md](MAP.md#what-zeal-sends)) | 3 s to connect, and 3 s for the whole handshake; 10 s for a probe's `getaddr` and `addr` dump, so 16 s for a whole probe (one the listener keeps then has a listener connection's limits); 3 minutes with no message on a listener connection; 30 s for a message after its first byte; 10 s for each write; 4 MiB in and out per probe, and per hour on a listener connection, counted as the bytes are read | The handshake must be the remote's `version` and then its `verack`; anything else in their place, or a second `version` later, closes the connection. Any refused frame, passed limit or spent budget closes it, and the close is kept by its kind only. A peer's raw address is read only to connect to it, to name it as `addr_recv` in Zeal's `version` to that same peer, and to key and check the crawl table; it is never printed or logged. A user agent is cut to printable ASCII before it is classified, and the connection's and the probe's `Debug` print counts only. Zeal answers with empty `addr`, `inv` and `headers` and a `notfound`, and never sends a message that relays anything ([MAP.md](MAP.md#what-zeal-sends)) |
| Block announcements on the listener's connections ([`p2p/crawl.rs`](../crates/launcher-core/src/p2p/crawl.rs)) | ≤ 6 distinct hashes timed per connection in any minute; ≤ 256 hashes kept, each for 10 minutes | Later hashes in that minute are ignored and the connection stays open; a hash counts once per connection; when the map is full, the oldest hash is dropped. A first sighting leaves the crawler with a place and an implementation, never an IP |
| A `getblock <hash> 2` answer from an own node, while Network crawling is on ([`origins.rs`](../crates/launcher-core/src/origins.rs), [MAP.md](MAP.md#block-origins)) | 1 MiB, as every call but the address book's; the first transaction only, the others skipped unread; the coinbase's hex ≤ 256 characters; a bucket of 6 calls that gets one back every 10 s (6 at once, then one every 10 s: ≤ 11 in any minute, 6 a minute sustained), and a hash that only one of several connections announced gets a call only while 4 or more are left | The `hash` must be the one asked for and the `height` a u32, else the answer is refused; over 1 MiB, the block keeps its place as "too large to read". The tag keeps printable ASCII only, ≤ 32 characters, every other byte (bidi and control characters among them) a space, and is shown as text, never markup. The call and the tag's read run under `catch_expected`: an RPC failure is logged by its kind, a panic as "reading a block panicked", never with its message, the answer's text or a tag |

## Release pipeline downloads

What the privileged `bundle_sign` job of
[`release.yml`](../.github/workflows/release.yml) downloads and runs, and how each item is
checked:

| What | From | Checked by |
| --- | --- | --- |
| GitHub Actions | `uses:` lines | pinned by commit SHA |
| rustup-init (Linux container) | static.rust-lang.org | sha256 in [`setup-tauri`](../.github/actions/setup-tauri/action.yml) |
| Rust toolchain | static.rust-lang.org | rustup's signed channel manifest |
| tauri-cli (and trunk, in `build` only) | their GitHub releases | sha256 per platform in [`.github/tool-versions.env`](../.github/tool-versions.env) |
| Artifact Signing client (Windows) | nuget.org | sha256 in `release.yml` |
| Stable, Beta and Nightly zebrad sidecars | `zebrad-<channel>-<target>` artifacts from `zebrad-sidecars.yml` | Stable and Beta Linux use Zebra's cosign signatures and provenance attestations; their other targets use the pinned release tags. Nightly is built from its exact pinned commit on every target. Every binary is version/commit checked, every Linux binary is glibc checked, and provenance is attested ([SIDECARS.md](SIDECARS.md)) |
| Offline Book, Config and Changes HTML | `zebra-docs` artifact from `zebrad-docs.yml` | generated from the exact three channel commits after all sidecar jobs pass; packaged as local resources, not fetched at runtime |
| AppRun, linuxdeploy (Linux AppImage) | tauri-apps/binary-releases, fetched by tauri-bundler | **nothing**; they never see the updater key (below) |
| linuxdeploy-plugin-appimage (Linux AppImage) | the moving `continuous` release of linuxdeploy/linuxdeploy-plugin-appimage, fetched by tauri-bundler | **nothing**; if the download fails, linuxdeploy uses its built-in copy; never sees the updater key |
| NSIS 3.13 and nsis_tauri_utils.dll (Windows) | tauri-apps/binary-releases, tauri-apps/nsis-tauri-utils, fetched by tauri-bundler | SHA-1 hard-coded in tauri-bundler |
| WebView2 bootstrapper | not downloaded at bundle time | the installer fetches it from Microsoft on the user's machine (default `downloadBootstrapper` mode) |

The tauri-bundler rows are from the tauri-bundler 2.10.4 source, the version tauri-cli
2.12.4 pins; re-check them when `TAURI_CLI_VERSION` changes. macOS bundling downloads
nothing.

The unverified Linux AppImage tools run inside `cargo tauri bundle`, so the updater key
is never in that process's environment, on any OS:

- `cargo tauri bundle` gets a throwaway minisign key generated in the job. (With
  `bundle.createUpdaterArtifacts`, tauri-cli signs the updater artifacts itself and fails
  without a key.) Its `.sig` files only record which files to sign.
- The "Sign the updater artifacts" step is the only step with `TAURI_SIGNING_PRIVATE_KEY`
  and its password. It runs only the sha256-pinned cargo-tauri,
  [`scripts/sign-updater-artifacts.sh`](../scripts/sign-updater-artifacts.sh) calling
  `cargo tauri signer sign --private-key-path <file> --app-version <version>` for each
  of those files (Linux AppImage and `.deb`, macOS `.app.tar.gz`, Windows NSIS
  `-setup.exe`). The key file is written with mode 0600 and deleted afterwards, and the
  password goes in the environment, not on the command line. `--app-version` writes the
  trusted comment the bundler writes (`timestamp:…\tfile:…\tversion:<version>`), which
  the updater's `requireSignedVersion` check reads. The script checks every new
  signature for that version and for the key ID of `plugins.updater.pubkey`.

This keeps the key from those tools, not the AppImage: a compromised AppImage tool can
still tamper with the AppImage it builds, which is then signed.

The platform signing stays inside `cargo tauri bundle`, so its credentials do share
the bundler's environment: macOS codesign and notarization (macOS bundling downloads
nothing) and the Windows `signCommand` through Azure OIDC (the only Windows downloads,
NSIS and `nsis_tauri_utils.dll`, are checked against SHA-1 hashes hard-coded in
tauri-bundler; SHA-1 is collision-prone but not known to allow a second preimage).

The unprivileged `build` job has no secrets, but what it compiles is what gets signed.
Besides the first table's Actions, rustup-init, toolchain, tauri-cli and trunk rows, it
runs two tools on the frontend that is embedded in the app:

| What | From | Checked by |
| --- | --- | --- |
| wasm-bindgen CLI, at the `wasm-bindgen` version in `Cargo.lock` | its GitHub release, installed by `setup-tauri` | sha256 per platform in [`.github/tool-versions.env`](../.github/tool-versions.env); `check-versions.sh` checks the pin against `Cargo.lock` |
| wasm-opt (binaryen `version_131`, trunk 0.22.0's default) | its GitHub release, installed by `setup-tauri` | sha256 per platform in `.github/tool-versions.env` |

trunk itself would otherwise download both, without a hash check. `setup-tauri` puts the
pinned ones first on `PATH` and sets `TRUNK_OFFLINE=true` and `TRUNK_TOOLS_WASM_OPT`: in
offline mode trunk downloads nothing and accepts a tool only at exactly the version it
requires, so the build fails rather than fetch a different one.

## Code signing

- macOS: Apple Developer ID, hardened runtime, notarization; all three channel sidecars
  are signed by the Tauri bundler. TODO: team ID and certificate holder.
- Windows: Azure Artifact Signing through GitHub OIDC, for installer, app and all three
  channel sidecars. TODO: identity and subscription owner.
- Linux: no platform signing; cosign and attestations only.

## Updater key custody and rotation

The updater uses a long-lived minisign key, because Tauri's updater has no keyless mode.
Its public key is compiled into every build from `plugins.updater.pubkey` in
[`src-tauri/tauri.conf.json`](../src-tauri/tauri.conf.json); the private key signs the
updater artifacts in the `release` environment.

- **Ceremony:** two maintainers, together, on an offline machine (no network, booted
  from a clean live image), with the same tauri-cli version that the release workflow
  pins (`TAURI_CLI_VERSION`):

  ```sh
  cargo tauri signer generate -w zeal-updater.key
  ```

  It asks for a password; always set one (never `--ci`, which leaves the key
  unencrypted). It writes `zeal-updater.key` (the encrypted private key) and
  `zeal-updater.key.pub` (the public key, base64). Record the public key's
  SHA-256 in this file, then copy the `.pub` contents into `plugins.updater.pubkey`
  in a reviewed PR. TODO: date, participants, public key fingerprint.
- **The placeholder:** until that PR merges, `pubkey` is `REPLACE_WITH_MINISIGN_PUBLIC_KEY`.
  A build with the placeholder rejects every update (the key does not decode), and
  `scripts/check-versions.sh` fails the release unless the repository variable
  `UPDATER_ENABLED` is `false`. Replace it before the first release with the updater.
- **Custody:** the encrypted key and its password are escrowed offline, separately, with
  two custodians; the CI copy lives only in the `release` environment's secrets
  `TAURI_SIGNING_PRIVATE_KEY` (the key file's contents) and
  `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`. TODO: where escrow copies are kept.
- **Rotation:** TODO: schedule and steps, including shipping the new public key in a
  release signed by the old one.
- **Compromise:** TODO: runbook (revoke, ship a key rotation, notify users). Updates
  are opt-in and every asset also carries a keyless cosign signature for out-of-band
  checks.

## What the updater verifies

The updater (`tauri-plugin-updater` 2.14) fetches `latest.json` over HTTPS from the
configured endpoint and treats it as untrusted: it is not signed. For the entry
matching this platform it then checks, before anything is installed:

1. **Newer only.** The announced version must be greater than the running one
   (`allowDowngrades = false`); otherwise there is no update.
2. **Signature.** The downloaded bytes must carry a valid minisign signature (the
   `.sig` file's content, embedded in `latest.json`) from the public key compiled into
   the app. minisign's global signature also covers the signature's trusted comment.
3. **Signed version.** With `requireSignedVersion = true`, the trusted comment must
   contain `version:<v>` and `<v>` must equal the version `latest.json` announces.
   This stops a tampered `latest.json` from pairing a new version number with an older,
   validly signed artifact (a downgrade). Signatures without a version are refused.

The plugin checks the signature when the download finishes, the launcher checks it
again (on a blocking thread) right before it stops zebrad, and the plugin checks once
more inside `install`. A package that fails is discarded and zebrad is never stopped
for it.

`requireSignedVersion` puts a requirement on how artifacts are signed: the signing tool
must write the version into the trusted comment. Verified in the tauri-cli 2.12.0 and
2.12.4 sources: `cargo tauri build` / `cargo tauri bundle` sign updater artifacts with
the bundle version (`timestamp:…\tfile:…\tversion:<version>`); `cargo tauri signer sign`
does so only with `--app-version <version>`, so never sign by hand without it. The
first signed release still has to confirm it on real assets (see
[RELEASING.md](RELEASING.md#before-publishing-a-release-with-the-updater)).

Not covered by the signature: `latest.json` itself (notes, date, URLs; only the TLS
connection to GitHub protects them), and anything that happens before the user opted
into updates (Off mode makes no requests). The UI therefore treats the release notes as
untrusted text: it shows a plain-text excerpt (no HTML, no links), and the only page it
opens about an update is the fixed releases page (`open_path("releases_page")`), never
a URL from the manifest.

## Releases Zeal downloads

Zeal downloads Zebra and Zakura releases on Linux, the only system both publish binaries
for, and a node runs one only once it passed these checks
([`releases.rs`](../crates/launcher-core/src/releases.rs),
[`releases/verify.rs`](../crates/launcher-core/src/releases/verify.rs); the download's cap and
sha256 in [`fetch.rs`](../crates/launcher-core/src/fetch.rs)). Every check fails
closed: a release that does not verify, or that a check cannot decide on, is refused, and
there is no switch to skip one.

1. **The signature over the checksums.**
   - Zebra: `SHA256SUMS` against `SHA256SUMS.sigstore.json` (keyless Sigstore, through
     `sigstore-verify` 0.18). The certificate must name exactly
     `https://github.com/ZcashFoundation/zebra/.github/workflows/zfnd-release-binaries.yml@refs/tags/<tag>`,
     issued by `https://token.actions.githubusercontent.com`, and chain to Sigstore's
     production root embedded in Zeal (no TUF: nothing about the root is fetched). Its SCT
     and its transparency-log entry must verify too. The commit the certificate names is
     kept. If Sigstore rotates its root or log keys, verification fails until a newer Zeal
     carries them.
   - Zakura: `SHA256SUMS.txt` against `SHA256SUMS.txt.minisig`, with Zakura's minisign key
     `RWTZkHOmfhxdQf43RZJyOawUNvMSlbPH539O9Y2Sir/ZHTihqnSO1RZn`, pinned in Zeal. The signed
     trusted comment must be exactly `zakura <tag> SHA256SUMS.txt`, so an older release's
     signed checksums cannot pass for another release.
2. **One checksum line.** Exactly one line of the checksums names the archive (Zakura's
   `./` before the name is dropped); none or two are refused.
3. **One file out of the archive.** Only the regular file `zebrad` (Zebra) or `bin/zakurad`
   (Zakura) is written, with mode 0755, into a new temporary folder. An archive that holds a
   symbolic or hard link, a device, an absolute path or `..`, the program twice or not as a
   regular file, that unpacks to more than 512 MiB or lacks the program is refused, and
   nothing it held is left behind.

Before step 3, the archive is downloaded into a temporary folder, up to 200 MB, and its
sha256 must equal the signed one. After it, the program must answer `--version` with the
tag's version, run with the environment its nodes get. Only then is the folder moved to
`<app data>/programs/<kind>/<tag>/`, with a `verified.json` recording what was checked. A
program that answers as another program or version is rejected. One that does not run on
this computer (a newer C library, a CPU it was not built for) is marked unsupported, in its
own words, not rejected: its archive's checksum was the signed one, so it is authentic.
Anything that fails removes the temporary folder. A release that fails verification is never
run, and this version of Zeal does not download it again, after a restart either
(`releases.json` keeps it); a newer Zeal, which may know a newer Sigstore root, tries once
more. Before every spawn of the program, crash restarts and the config editor's restarts
included, its size and sha256 are checked against `verified.json` again: a program changed on
disk since is not run (the spawn fails before anything runs, "does not match its
verification"). The next start, or a download asked for in the UI, checks it the same way and
downloads and verifies the release again.

The checksums, signatures and bundles are read up to 64 KiB each.

## Rollback policy

Roll forward only. The updater never installs an older version (`allowDowngrades =
false`, and the signed version check above), so a bad release is fixed by a newer one:
move "latest" back to the previous good release to stop the rollout, then ship a patch
release ([RELEASING.md](RELEASING.md#bad-release-runbook)). A user who wants to go
back reinstalls a previous installer from the releases page by hand, which the
post-update recovery screen links to.

Launcher rollback does not make a Zebra database downgrade safe. Newer Zebra state cannot
safely be reopened by an older zebrad. Beta and Nightly are offered only while they are
newer than Stable, so a Stable node cannot be switched to an older prerelease; Node
settings warns before a node's channel is switched, and a separate node is the safe way to
try another channel; do not rename sidecars or reuse another node's state to get around
it. The
post-update health gate also rejects a running sidecar whose RPC-reported base version
does not match its node's channel pin. Build metadata does not relax the base-version
check: when it reports a commit hash, the hash must also match the pinned commit. A
base-version or reported-commit mismatch fails promptly.

## Exception to Zebra ADR 0008

Zebra's ADR 0008 prefers keyless signing. The minisign updater key is a documented
exception: Tauri's updater verifies only minisign signatures with a public key compiled
into the app. Everything else (cosign signatures, attestations) is keyless.
TODO: link ADR 0008 and record the maintainers' sign-off.

## Verifying a download

Every release asset is listed in `SHA256SUMS`. `SHA256SUMS` is signed keylessly with cosign
by `release.yml` running for the release's tag, and every asset and `SHA256SUMS` itself has
a build provenance attestation from the same workflow run. These are the commands
`release.yml` puts in each release's notes. Download the assets you want, `SHA256SUMS` and
`SHA256SUMS.sigstore.json` into one folder, set `TAG` to the release's tag, then:

```sh
TAG=v0.2.0
# 1. SHA256SUMS was signed by this repository's release workflow for this tag.
cosign verify-blob SHA256SUMS --bundle SHA256SUMS.sigstore.json \
  --certificate-identity "https://github.com/ZcashFoundation/zebra-launcher/.github/workflows/release.yml@refs/tags/$TAG" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
# 2. The downloaded files match it.
sha256sum -c --ignore-missing SHA256SUMS
# 3. Each file was built by that workflow from that tag.
gh attestation verify zeal_0.2.0_x86_64.AppImage --repo ZcashFoundation/zebra-launcher \
  --signer-workflow ZcashFoundation/zebra-launcher/.github/workflows/release.yml \
  --source-ref "refs/tags/$TAG"
```

For the `zeal-headless` tarball the same three steps apply, with the tarball's name in step 3:

```sh
gh attestation verify zeal-headless-0.2.0-x86_64-unknown-linux-gnu.tar.gz \
  --repo ZcashFoundation/zebra-launcher \
  --signer-workflow ZcashFoundation/zebra-launcher/.github/workflows/release.yml \
  --source-ref "refs/tags/$TAG"
```

`--signer-workflow` and `--source-ref` matter: `--repo` alone accepts an attestation made
by any workflow of this repository on any branch, such as the sidecar attestations every
weekly `bundle.yml` run makes.

After installing:

- **macOS:** `spctl -a -vv "/Applications/Zeal.app"` reports a notarized
  Developer ID.
- **Windows:** `Get-AuthenticodeSignature <installer>` reports `Valid`.

The bundled Stable and Beta Linux zebrads are verified at build time against Zebra's own
signatures (`cosign verify-blob` and `gh attestation verify`). Stable and Beta macOS and
Windows binaries are built from their pinned tags; Nightly is built from its exact pinned
commit on every target. This repository's CI checks and attests all of them. The offline
HTML documentation is generated from the same exact commits and packaged with the app,
so reading it introduces no runtime download or remote-content trust decision.
