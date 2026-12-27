# The website

`zeal-headless` serves the desktop's interface to a browser ([HEADLESS.md](HEADLESS.md#the-website)
covers the listener, the files and their headers). A browser signs in with a token and gets a
session cookie. An admin session has every control the desktop has, but for what only works on
the server's own screen: the Grafana and Docs pages, the folder buttons, diagnostics, the
updater, the first run and the bundled zebrad. A viewer session reads what the desktop shows,
says "read-only" beside Sign out, shows its forms read-only (Zeal settings as plain values,
such as "Network crawling: off" and "Webhook: configured"; a node's Settings tab with its
fields disabled and no save bar), and has no control that changes
anything ([Commands](#commands)). The theme is each browser's own, kept in its local storage
and following `prefers-color-scheme` until one is chosen: admins and viewers both choose it in
Zeal settings, and the sign-in page wears it too. A server with no node, none yet or none left after a
reload or a removal (an admin may remove the last node, which the desktop keeps), shows the
overview, which says so, and no node page. The layout is the desktop's, one for any number of
nodes: the sidebar and the node header ([MULTI-NODE.md](MULTI-NODE.md#layout)).

Zeal serves plain HTTP on loopback only by default. Reach it through an SSH tunnel, or serve it
to other computers through a reverse proxy that does TLS, on a hostname of its own.

## Set up on loopback

```sh
zeal-headless token admin        # the token, then admin_token = "sha256:..."
zeal-headless token viewer       # optional: a read-only token
sudoedit /etc/zeal/headless.toml # put the hash lines under [web]
sudo systemctl restart zeal-headless
ssh -L 9901:127.0.0.1:9901 server
```

Then open `http://localhost:9901/` on your own computer and sign in with the token. The website
listens only once `admin_token` is set, and binds at the start: the first token needs a restart.

## Tokens

- `zeal-headless token admin|viewer` prints a new token once, `zeal_a_` (or `zeal_v_`) and 43
  random characters (32 bytes of the system's generator, base64url), and under it the line for
  `headless.toml`. The file holds only the token's sha256, never the token. Secret scanners can
  match `zeal_[av]_[A-Za-z0-9_-]{43}`.
- **The role is the key's.** A token signs in as the role of the key that holds its hash. One
  whose prefix names the other role (a `zeal_v_` token pasted into `admin_token`) is refused, and
  the log says once: `web: a viewer token matches admin_token; fix headless.toml`.
- **Rotation.** Run the command again, replace the line, and `systemctl reload zeal-headless`.
  The reload applies the tokens as soon as it reads the file, even one whose new `data_dir`
  waits for a restart or whose node it refuses ([HEADLESS.md](HEADLESS.md#reloading)), and logs
  `web: tokens reloaded`; `systemctl reload` still fails on a file `check` refuses. Every session signed in with a hash that its role's key no longer
  holds ends at once, for good, even if a later reload puts the hash back: a new `admin_token`
  ends the admin sessions only, removing `viewer_token` ends every viewer's, and swapping the two
  ends both.
- **Keep the admin token like an SSH key.** Whoever has it controls the nodes as the `zeal`
  user. Whoever can write `headless.toml` can make themselves admin, so `check` warns when the
  file or its folder is writable by group or others.

## Sign-in and sessions

The sign-in page sends the token once, only from a secure context (https, or `localhost`), and
keeps it nowhere but its field. The server never takes a token in a URL: `?token=` is ignored.
Under its title it says where a token comes from: "Use the admin or viewer token from
`zeal-headless token`". A first sign-in reads "Sign in to Zeal": without a session the server
names nothing. When it shows over a page whose session ended, that page was told the server's
name, and the title gives it: "Sign in to Zeal: bench-1".

| Request | Answer |
|---|---|
| `POST /api/v1/login` with `{"token":"..."}` | 204 with a new session's cookie. 401 with the fixed body `not signed in` for any other token. The body is at most 256 bytes (413) and must arrive within 2 s (408) |
| `POST /api/v1/logout` | 204, ending the session, with the cookie cleared (`Max-Age=0`) |
| `GET /api/v1/session` | 200 with `{role, expires_in, name, version, ui_build, default_data_dir}` (launcher-types' `WebSession`) |
| Any other `/api/` route without a session, the session route included | 401 with the fixed body, which names no server, version or path |
| `GET` or `HEAD` to the sign-in or sign-out routes, or another method than `GET` to the session's | 405 |

- **Sessions** live in memory only: a restart signs everyone out. A sign-in always makes a new
  id (32 random bytes); a cookie it presents is never reused, so no one can plant one.
- **Lifetimes** are absolute: 8 hours for an admin, 24 for a viewer, whatever the session does.
  When a session ends while its page is open, the sign-in page shows over it. Signing in again
  with the same role on the same server carries on in the page, keeping unsaved drafts; another
  role, or a server since upgraded, reloads it.
- **At most 8 admin and 32 viewer sessions.** A sign-in past them ends its own role's oldest
  session, so a viewer token never signs an admin out.
- **Audit.** The log says `web: s3 admin signed in` and `web: s3 admin signed out`: the
  session's number and its role, never the token, the cookie or the client's address.
- Every `/api/` answer carries `Cache-Control: no-store`, refusals included.

### The cookie

- Through an https page: `__Host-zeal=<id>; Path=/; Secure; HttpOnly; SameSite=Strict;
  Max-Age=<seconds>`. The `__Host-` prefix keeps it to this host, path `/` and https.
- Through an http page of this computer (an SSH tunnel to `localhost`, `127.0.0.1` or `[::1]`):
  `zeal-<port>=<id>; Path=/; HttpOnly; SameSite=Strict; Max-Age=<seconds>`, without `Secure`,
  with the port of `Host` (80 without one), so tunnels to two ports keep a cookie each.
- A session answers only through the `Host` it signed in through, which a browser cannot
  change. That does not stop a replay: Zeal reads loopback from `Host` alone, and browsers send
  a `localhost` cookie to every port of it, so another local web app the browser opens (a dev
  server, say) receives `zeal-<port>`, and whoever reads it there can send it with any HTTP
  client and `Host: localhost:<port>`. Tunnel to a loopback address of its own, whose cookies
  no other app receives, and sign out when done: `ssh -L 127.0.0.2:9901:127.0.0.1:9901 server`,
  then `http://127.0.0.2:9901/` (macOS needs `sudo ifconfig lo0 alias 127.0.0.2` first).
- Through any other `Host` only `__Host-zeal` is read: a `zeal` cookie a sibling subdomain sets is
  ignored.

## Origin and Host

Every request needs exactly one `Host` (400), and a `GET` has no body (400). A request to
`/api/` that is not a `GET` (sign-in, sign-out and the commands) must also:

1. carry `Origin: https://<Host>`, or `http://<Host>` when `Host` names this computer
   (`localhost`, `127.0.0.0/8` or `[::1]`, never a name that only starts with one, such as
   `127.0.0.1.nip.io` or `localhost.example.org`), case aside; else 403;
2. carry no `Sec-Fetch-Site` other than `same-origin`; else 403;
3. be `Content-Type: application/json`; else 415. A JSON POST from another site needs a CORS
   preflight, which is refused: Zeal sends no `Access-Control-*` header.

A `GET` to `/api/` that the browser says another site's page asked for (`Sec-Fetch-Site:
cross-site` or `same-site`) gets 403.

There is no allow-list of hosts. The proxy passes the browser's `Host` on, port included, and a
proxy that rewrites it makes every sign-in fail with 403, so the mistake fails closed (the
sign-in page says so). A DNS-rebinding page can load the page and its files, which hold no data,
but gets no cookie and cannot sign in. Zeal reads no `X-Forwarded-For`, `-Proto` or `-Host`: the
cookie's form and the origin allowed come from `Host` and `Origin` alone, and Zeal decides
nothing by a client's address.

Failed sign-ins, the requests these checks refuse and those refused for their role are counted,
and logged at most once a minute, as `web: N failed sign-ins, R refused for their role, O refused
for their origin`. There is no lockout and no
delay: a 256-bit token cannot be guessed online, and a lockout would let anyone lock the admin
out.

## Commands

The interface runs the desktop's commands as `POST /api/v1/invoke/<command>`, with the
argument object the desktop's interface sends (camelCase keys; others are ignored). Its log
comes from `log_history` every second, and the node list, statuses, herds, a full tick and what
headless.toml owns from `web_poll` every 5 s, only while its page is shown. With no answer for 15 s (Zeal stopped,
the network dropped, or the proxy answers an error) the page says it lost contact since its
last answer, and holds its clock there, so no node reads "RPC not answering" for the server's
silence, until an answer comes. A page shown again, or signed in again, holds its clock from the
show until its first answer, and counts its 15 s from the show.

`zeal-headless top --url` ([HEADLESS.md](HEADLESS.md#terminal-view)) uses `get_status_doc`,
`list_nodes`, `log_history` and, for an admin, `start_node`, `stop_node` and `restart_node`,
with the same sign-in, Origin and session rules as a page.

| Role | Commands |
|---|---|
| Viewer and admin | `list_nodes`, `get_status`, `log_history`, `read_config`, `get_settings`, `get_node_peers`, `get_peers`, `get_origins`, `get_series`, `compare_nodes`, `get_peer_history`, `get_herd`, `get_status_doc`, `get_perf_view`, `list_releases`, `node_ids_with_files`, `web_poll` |
| Admin, writes | `add_node`, `update_node`, `remove_node`, `start_node`, `start_node_killing_stale`, `stop_node`, `restart_node`, `apply_config`, `reset_config`, `set_settings`, `choose_data_dir`, `delete_node_data`, `fetch_release`, `refresh_releases`, `geoip` |
| Admin, reads of the server's files | `check_program`, `free_space` |
| Not routed (404) | the log stream, the page's visibility, opening a folder and the file pickers, which the browser handles; first run, the bundled zebrad's docs, diagnostics and the updater, which are the desktop's |

They differ from the desktop's in a few ways:

- `get_settings` gives no webhook or heartbeat URL, and `set_settings` keeps the current ones
  whatever it is sent: they often hold a token. Zeal settings shows the first digits of the
  webhook URL's sha256 in their place, or says the server has none, read again each time the
  page comes on screen.
- `read_config` gives a viewer the file with the value of each credential key (Zakura's
  `zakura_node_secret_key`, a `password`, `token` or `cookie`, as diagnostics redacts them) as
  `"[redacted]"`, and an empty `token`, which no save takes.
- `add_node` and `update_node` refuse a bundled zebrad, which only the desktop has (422).
- What `headless.toml` names is the file's ([What headless.toml owns](#what-headlesstoml-owns)).
- `log_history` answers from `since` as the desktop's stream starts: a gap marker for the lines
  the ring of 2,000 lost (the page shows the marker and asks for nothing more), and the whole
  ring for a `since` past its newest line. An answer holds
  at most 256 KiB of lines, but at least one; the next asks from the last `seq` + 1.
- `get_series` and `compare_nodes` take at most 10 names (8 nodes, `zeal` and `machine`), each
  repeat counted once (400).
- `free_space` answers null when the volume's free space is not read within 5 s, as on a
  mount that stopped answering, so its read does not hold an admin read permit.

| Answer | When |
|---|---|
| 200 with the value as JSON | the command gave one |
| 422 with the error as JSON | the command failed: the error the desktop's interface gets |
| 400 | arguments that do not parse or that the command lacks, or more than 10 names |
| 401 | no session ([Sign-in and sessions](#sign-in-and-sessions)) |
| 403 | a viewer asks for an admin's command, checked before the body is read; or a refused origin |
| 404 | a command the website does not route |
| 405 | another method than `POST` |
| 408, 413 | a body that does not arrive within 10 s, or over 16 KiB (64 KiB for `apply_config`) |
| 503 with `Retry-After: 5` | no permit within 10 s, or Zeal is stopping |

Every body but a 200's and a 422's is fixed per status and never repeats the request. The
interface says a 413 is too large (a config at most 64 KiB), 400, 404, 405 and 408 that the
website refused the request, and any other status that Zeal did not answer. A role's
reads run 4 at a time, so a viewer never takes an admin's permits, and the writes 16, so "Start
all" runs beside a long config save. The history (`get_series`, `compare_nodes`,
`get_peer_history`) is read on the Recorder's one thread, which every session shares: a viewer's
reads of it run one at a time, so an admin's wait behind one at most. A command runs to its end, holding its permit, even when its
client goes; its answer holds the permit until it is written. At `SIGTERM` the writes in flight
end (10 s at most) before the nodes stop, and every later write gets 503.

The log has one line per admin write, and one per `check_program`, with the session, the command
and its node only, never an argument or a path: `web: s3 admin stop_node node=zebrad-testnet`.

### What headless.toml owns

A change to what headless.toml names is refused with 422 and the reason;
[HEADLESS.md](HEADLESS.md#the-file-and-launcherjson) has the rules. The interface does not send
one: each `web_poll` answer's `owns` says what the file owns now (launcher-types' `FileOwns`),
and the pages show it read-only with a "set in headless.toml" tag.

| `owns` key | What the page shows read-only |
|---|---|
| `nodes`: the ids of the nodes the file names, or follow mode runs | On the node's Settings: its start when Zeal opens, program, network, data folder (no "Change…") and ports. Remove node is gone; "Delete chain data" stays |
| `crawl` (`[map] crawl`) | Zeal settings' Network crawling. The Peers map says "Network crawling is off in headless.toml" instead of "Turn on Network crawling in Settings" |
| `perf` (`[perf]`) | Zeal settings' Measure block arrival, and the Compare page's baseline, as its name. Compare's empty card says "Arrival measuring is off in headless.toml" instead of linking to Zeal settings |
| `alerts` (`[alerts]`) | The Alerts choices (JSON, digest, UNREACHABLE) |
| `status_addr` | The status server's address, as one line |
| `geoip` (`[map] geoip = true` in the file Zeal started with) | The map has no download, update or Cancel button: Zeal keeps the table current itself |

A save sends no change to an owned key, even from a form filled before a reload made it the
file's: Zeal settings keeps those keys as stored, and node Settings leaves the program, ports,
network and turning off the start out of `update_node`. Alerts' Save bar goes when the file sets
both `[alerts]` and `status_addr`.

`set_settings` also refuses a `status_addr` that is `[web] listen`, or its port where either is
`0.0.0.0` or `[::]` (422): one of the two could not listen there.

Zeal settings reads the settings again before each change it stores (a switch as it changes,
the Alerts form on Save) and sends only that change over them, so a tab opened earlier does not
undo another admin's change or the reloaded file's keys.

### What an admin token can do

Everything the desktop can, which includes running programs as the `zeal` user: a node may run
any file by its path, `check_program` runs any path with `--version`, and a config edit chooses
where zebrad writes. Config edits cannot move a node's RPC listener or turn off its cookie
auth: those keys are Zeal's. Keep the admin token like an SSH key.

What a leaked admin token did can outlast its rotation. After a leak:

1. rotate both tokens ([Tokens](#tokens));
2. review `launcher.json`'s nodes and the programs they run;
3. review the data folder and the `zeal` user's crontab and files.

### Privacy: who sees what

**The website shows the IP addresses of your nodes' peers.** Anyone signed in, viewers included,
sees what the desktop shows. A viewer token is as sensitive as that data.

| Data | Admin | Viewer | Not signed in |
|---|---|---|---|
| Nodes, status, resources, charts, herd, alerts, comparison, performance | yes | yes | no |
| Peer IPs, ports and user agents; the Peers page's prefixes and counts; address books; the map | yes | yes | no |
| Node logs, which hold peer IPs and paths | yes | yes | no |
| zebrad.toml, data and program paths, pids, process names | yes | yes | no |
| The credentials in a node's config file, such as Zakura's `zakura_node_secret_key`, also where a node's log quotes them | yes | no | no |
| `check_program`, `free_space` | yes | no | no |
| Tokens, session ids, webhook and heartbeat URLs, diagnostics | never | never | never |
| The page and its files, which hold no data | yes | yes | yes |

Zeal keeps peer data in memory only, as on the desktop: a book view fetches a node's address
book at most once every 5 minutes, and drops it 10 minutes after the last view. Nothing new is
written to disk or to a log. Every `/api/` answer is `no-store`, so the browser keeps none on
its disk; the proxy sees everything in transit (`proxy_max_temp_file_size 0` keeps it off
nginx's disk).

## A hostname of its own

Serve Zeal at the root of a hostname that serves nothing else, such as `zeal.example.org`. Any
page on the same origin passes the Origin check, and `Path=/` sends the cookie to every app's
backend there. Zeal cannot be served under a path prefix.

## Reverse proxy

Zeal trusts the proxy to end TLS, to pass the browser's `Host` on as it came, port included, and
to buffer request bodies, so a slow client waits at the proxy rather than in one of Zeal's 64
connections. The proxy must refuse any other `Host`: one such as `localhost:9901` would reach
Zeal as a request of this computer, which takes the tunnel's `zeal-<port>` cookie. Caddy
answers only its site's hostname; nginx needs the `if` below.

Caddy, with automatic HTTPS:

```caddyfile
zeal.example.org {
	header Strict-Transport-Security "max-age=31536000"
	encode gzip                       # the JSON answers; Zeal's assets are already gzip
	reverse_proxy 127.0.0.1:9901 {    # passes Host on
		request_buffers 512k          # a slow request body waits here, not in one of Zeal's 64 connections
	}
}
```

nginx:

```nginx
limit_conn_zone $binary_remote_addr zone=zeal_conn:1m;
limit_req_zone  $binary_remote_addr zone=zeal_login:1m rate=10r/m;
server {
    listen 443 ssl;
    http2 on;
    server_name zeal.example.org;       # a hostname that serves nothing else
    # Any other Host, which nginx would pass on, is refused: none can claim this computer.
    if ($http_host !~* "^zeal\.example\.org(:443)?$") { return 421; }
    ssl_certificate     /etc/letsencrypt/live/zeal.example.org/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/zeal.example.org/privkey.pem;
    add_header Strict-Transport-Security "max-age=31536000" always;
    gzip on;
    gzip_types application/json;
    proxy_http_version 1.1;
    proxy_set_header Connection "";
    # The browser's Host as sent, port included: nginx sends 127.0.0.1:9901 without this
    # line, and $host drops a port other than 443. Either way every sign-in gets 403.
    proxy_set_header Host $http_host;
    proxy_read_timeout 75m;             # a Stop waits up to its grace (at most 1 h), a Start may download
    proxy_max_temp_file_size 0;         # peer lists and logs never spill to the proxy's disk
    limit_conn zeal_conn 16;            # request bodies are buffered by default (proxy_request_buffering)
    limit_req_status 429;               # the sign-in page says "Too many sign-ins" for 429, not 503
    location = /api/v1/login { limit_req zone=zeal_login burst=5 nodelay; proxy_pass http://127.0.0.1:9901; }
    location / { proxy_pass http://127.0.0.1:9901; }
}
```

- **Long commands.** A Start or config save waits for a release to download and for the
  node's RPC; a Stop waits up to the node's stop grace, at most an hour. Caddy waits as long as
  it takes; nginx's `proxy_read_timeout` above covers an hour's grace and a quarter hour's
  download. A proxy that stops waiting answers 504: the page then says the command may still be
  at work, and the node's status shows how it ended.
- **Rate limits.** Limits per client address belong at the proxy. Caddy's core has none: use
  fail2ban on its log, or nginx's `limit_req` above.
- **Access logs.** Caddy leaves `Cookie` and `Set-Cookie` out of its access log by default, and
  nginx's `combined` format logs no header. Neither logs the sign-in's body.
- **Basic auth** is not needed, but may stay in front as a second layer: the page's requests
  send the browser's credentials.
- **Firewall.** Keep ports 9900 (the status server) and 9901 closed to other computers.
- **A proxy on another computer.** `[web] listen` may then be an address beyond loopback.
  `check` warns that the hop from the proxy to Zeal is plain HTTP: let only the proxy's address
  reach it in the firewall.
