# Uninstall

Removing the app does not remove the chain state unless you ask for it. Mainnet state is
hundreds of GB.

## Where things live

The app identifier is `org.zfnd.zeal`.

| What | Location |
| --- | --- |
| Chain state (default) | `<app_local_data_dir>/state`, or the data dir you chose at first run |
| RPC cookie | `<app_local_data_dir>/rpc` |
| `zebrad.toml`, `launcher.json` (and `launcher.json.v<version>`, kept from before an upgrade), `zeal.lock` (held while Zeal runs) | `<app_config_dir>` |
| Logs (`launcher.<date>.log`, `zebrad.log`) | `<app_log_dir>` |
| Each node added later: its `zebrad.toml`, cookie, `zebrad.log`, default chain state and stored history | `<app_local_data_dir>/nodes/<id>` |
| The first node's stored history (`history/`, `node.json`, `runs.jsonl`) | `<app_local_data_dir>` |
| Zeal's own history and the computer's | `<app_local_data_dir>/zeal/history`, `<app_local_data_dir>/zeal/machine` |
| Downloaded Zebra and Zakura releases (Linux): each verified program with its `verified.json`, in `<kind>/<tag>/` | `<app_local_data_dir>/programs` |
| The release lists Zeal fetched last, with their ETags, and the releases it retired or rejected (Linux) | `<app_local_data_dir>/zeal/releases.json` |
| The GeoIP table built from DB-IP City Lite, public data only, and its download while an update runs ([MAP.md](MAP.md#geoip)) | `<app_local_data_dir>/zeal/geoip` |

A stored history holds a node's resources, heights and peers (Zeal's and the computer's
resources): a row every 10 seconds for 2 days, every minute for 31 days and every 10 minutes
for 2 years, about 33 MB each, up to about 53 MB just before its oldest files go; all of them
together stay under 1 GiB.

| OS | `app_local_data_dir` / `app_config_dir` |
| --- | --- |
| Linux | `~/.local/share/org.zfnd.zeal` / `~/.config/org.zfnd.zeal` |
| macOS | `~/Library/Application Support/org.zfnd.zeal` (both) |
| Windows | `%LOCALAPPDATA%\org.zfnd.zeal` / `%APPDATA%\org.zfnd.zeal` |

`<app_log_dir>` is `~/.local/share/org.zfnd.zeal/logs` on Linux,
`~/Library/Logs/org.zfnd.zeal` on macOS and
`%LOCALAPPDATA%\org.zfnd.zeal\logs` on Windows.

These are Tauri's `app_config_dir`, `app_local_data_dir` and `app_log_dir` for the
identifier (`src-tauri/src/paths.rs`), so they follow Tauri's path resolver on each OS.

### Where the chain state lives

| Data dir | Chain state (`state.cache_dir`) |
| --- | --- |
| Default | `<app_local_data_dir>/state`, for example `~/.local/share/org.zfnd.zeal/state` (Linux), `~/Library/Application Support/org.zfnd.zeal/state` (macOS), `%LOCALAPPDATA%\org.zfnd.zeal\state` (Windows) |
| Chosen at first run or in the node's Settings | `<chosen dir>/state` |

zebrad creates `state/v<N>/<network>` below that. Changing the data dir does not move
existing state; the old directory stays until you delete it.

### Delete node data

The node's **Settings → Remove → Delete chain data (keep the node)…** (only while the node is stopped or failed, for any number of nodes, after you type
`delete` to confirm) removes the current chain state directory, `<data dir>/state`, and the
node's stored history (`history/`, `node.json` and `runs.jsonl`, in `<app_local_data_dir>`
for the first node and in `nodes/<id>` for the others), which starts again from nothing:
`zebrad.toml`, `launcher.json` (the launcher settings), the logs
and the RPC cookie stay, and the next start syncs from scratch. It shows how much space was freed when Zeal knows it (it does not
measure the state just to count it); otherwise it says only that the data was deleted. When the node's data folder is missing
(its disk unplugged, or the mount or network share it is in not mounted), it deletes nothing, the history
included, and says so: connect the disk and try again. A data folder that is itself a mount point (for
example `/mnt/ssd` from `/etc/fstab`, picked as the data folder) is an empty folder while its disk is not
mounted, which Zeal cannot tell apart from a node that has not synced yet: it frees 0 bytes and deletes the
history (a removal with its data deletes `nodes/<id>` too), and the chain stays on the disk, so mount it
first. It refuses to delete anything that is not a `state` directory inside
the launcher's data dir or the data dir chosen in the settings. It also deletes nothing while a
zebrad from an earlier Zeal run still has the chain open (on macOS, one outlives a force-quit Zeal),
as that would free none of its space: the error names its pid, so stop it and try again. A data dir you chose
yourself is never removed by an uninstaller; delete it by hand if you no longer want it.

With several nodes, a node's **Settings → Remove → Remove node…** asks whether to keep its data or
delete it. Deleting removes its chain state with the same rules and then, for a node added
later, the rest of its `nodes/<id>` folder. For the first node, whose files sit in the
launcher's own folders, its stored history goes too (`history/`, `node.json` and `runs.jsonl`
in the data dir); its `zebrad.toml` and logs stay. A chain state whose data folder is missing
stays where it is, and the error names it. The removal stops there, so the node's other files
stay too: its `nodes/<id>` folder (`zebrad.toml`, logs, RPC cookie and history), or the first
node's stored history. Delete them by hand: while `nodes/<id>` is there, no new node gets its id.
Kept data stays where it is; delete it by hand if you no longer want it.

## Linux

- **AppImage:** delete the `.AppImage` file, and the copies of zebrad the launcher keeps
  outside the AppImage mount, one for each channel a node ran:
  `~/.local/share/org.zfnd.zeal/sidecar/<stable|beta|nightly>/<launcher version>/zeal-zebrad[-beta|-nightly]`
  (whenever it copies one, the launcher deletes the copies older launcher versions left in
  every channel's folder, never the current version's, and leaves a folder that holds
  anything else, such as a node's chain state). Deleting
  `~/.local/share/org.zfnd.zeal/sidecar/` removes them all.
- **deb:** `sudo apt remove zeal-app` (the package installs `/usr/bin/zeal-app`,
  `/usr/bin/zeal-zebrad`, `/usr/bin/zeal-zebrad-beta` and `/usr/bin/zeal-zebrad-nightly`).

Then remove the directories above to delete state, config and logs.

## macOS

Quit the launcher (tray → Quit), then move "Zeal" from Applications to the
Trash. Remove `~/Library/Application Support/org.zfnd.zeal` (state and config)
and `~/Library/Logs/org.zfnd.zeal` (logs). Whether macOS keeps a webview cache
for the identifier elsewhere has not been checked on an installed bundle.

## Windows

Settings → Apps → Installed apps → Zeal → Uninstall. The NSIS uninstaller
offers to delete app data, which covers the default data dir. A data dir you chose
yourself stays. The uninstaller's exact wording has not been checked on an installed
bundle.

## zeal-headless

From the folder a release tarball unpacks to ([HEADLESS.md](HEADLESS.md#uninstall), which has
the same steps by hand):

```sh
sudo ./install-headless.sh uninstall            # the service, its unit and override, the binary
sudo ./install-headless.sh uninstall --purge    # also /etc/zeal (config, secrets.env) and the zeal user
```

Neither deletes the data folder, `/var/lib/zeal` under the unit (`data_dir` or
`~/.local/share/zeal-headless` when run by hand): every node's chain data in `nodes/<id>`,
hundreds of GB on Mainnet, the downloaded releases, the stored history, and `launcher.json`
(with its `launcher.json.v<N>` copies), which holds the config's webhook URLs. Delete it by hand
once the service is stopped: `sudo rm -r /var/lib/zeal`.

## Leftovers from development builds

Development builds of Zeal had public services: a light client server behind a TLS front
door, with zingod as an optional backend. Zeal no longer has them and removes nothing they
left. With Zeal stopped, delete by hand:

- `<app_local_data_dir>/public`: the ACME account keys, the certificates and their private
  keys (`certs/<name>/key.pem`), `state.json`, zingod's `zingod-<network>.toml` and `.pid`,
  and tokens kept in files instead of the keychain (`secrets/`).
- zingod's index, tens of GB: `<first node's data dir>/zingod/<network>`, or the folder the
  light client server recorded when zingod was first chosen.
- zingod's logs, `zingod-<network>.log` in `<app_log_dir>`, and, from an AppImage, its copy
  in `<app_local_data_dir>/sidecar/zingod/`.
- The DuckDNS token in the OS keychain: service `org.zfnd.zeal`, account
  `dns:duckdns:duckdns.org`, or, from earlier development builds,
  `dns:duckdns:<your name>.duckdns.org`. Check for both.
- A router port forward or firewall rule you added for the light client server.

A `zebrad.toml` the light client server changed may keep `rpc.lightwalletd_listen_addr`:
zebrad then goes on serving its light wallet endpoint on loopback. Zeal leaves the key to
you; remove it in the node's Settings → Advanced if you don't want the endpoint.

## Leftovers from v0.0.0-alpha.4

The old prototype kept a `zebrad.toml` next to the app and its chain state in zebrad's
default cache dir: `~/.cache/zebra` (Linux), `~/Library/Caches/zebra` (macOS),
`%LOCALAPPDATA%\zebra` (Windows). Zeal does not import or delete them; see
[Troubleshooting](TROUBLESHOOTING.md#a-chain-state-from-v000-alpha4). Delete the old app and
that cache directory by hand, but only if no zebrad you run yourself uses it.
