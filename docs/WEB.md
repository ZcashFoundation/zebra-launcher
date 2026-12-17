# The website

`zeal-headless` serves the desktop's interface to a browser ([HEADLESS.md](HEADLESS.md#the-website)
covers the listener, the files and their headers). A browser signs in with a token and gets a
session cookie. An admin session is meant to have every control the desktop has, and a viewer
session to read and change nothing: the routes that run the commands come in a later version,
and until then the website answers only the sign-in routes below.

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
  The reload reads the tokens before anything else it applies, a new `data_dir` that waits for a
  restart included, and logs `web: tokens reloaded`. Every session signed in with a hash that its
  role's key no longer holds ends at once: a new `admin_token` ends the admin sessions only,
  removing `viewer_token` ends every viewer's, and swapping the two ends both.
- **Keep the admin token like an SSH key.** Whoever has it controls the nodes as the `zeal`
  user. Whoever can write `headless.toml` can make themselves admin, so `check` warns when the
  file or its folder is writable by group or others.

## Sign-in and sessions

The sign-in page sends the token once, only from a secure context (https, or `localhost`), and
keeps it nowhere but its field. The server never takes a token in a URL: `?token=` is ignored.

| Request | Answer |
|---|---|
| `POST /api/v1/login` with `{"token":"..."}` | 204 with a new session's cookie. 401 with the fixed body `not signed in` for any other token. The body is at most 256 bytes (413) and must arrive within 2 s (408) |
| `POST /api/v1/logout` | 204, ending the session, with the cookie cleared (`Max-Age=0`) |
| `GET /api/v1/session` | 200 with `{role, expires_in, name, version, ui_build, default_data_dir, releases_offered, bundled_offered}` (launcher-types' `WebSession`) |
| Any other `/api/` route without a session, the session route included | 401 with the fixed body, which names no server, version or path |
| `GET` or `HEAD` to the sign-in or sign-out routes, or another method than `GET` to the session's | 405 |

- **Sessions** live in memory only: a restart signs everyone out. A sign-in always makes a new
  id (32 random bytes); a cookie it presents is never reused, so no one can plant one.
- **Lifetimes** are absolute: 8 hours for an admin, 24 for a viewer, whatever the session does.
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
- A session answers only through the `Host` it signed in through. Browsers send a `localhost`
  cookie to every port of it; this binding keeps a copy taken there from working elsewhere.
- Through any other `Host` only `__Host-zeal` is read: a `zeal` cookie a sibling subdomain sets is
  ignored.

## Origin and Host

Every request needs exactly one `Host` (400). A request to `/api/` that is not a `GET` (sign-in,
sign-out and, later, the commands) must also:

1. carry `Origin: https://<Host>`, or `http://<Host>` when `Host` names this computer
   (`localhost`, `127.0.0.0/8` or `[::1]`, never a name that only starts with one, such as
   `127.0.0.1.nip.io` or `localhost.example.org`), case aside; else 403;
2. carry no `Sec-Fetch-Site` other than `same-origin`; else 403;
3. be `Content-Type: application/json`; else 415. A JSON POST from another site needs a CORS
   preflight, which is refused: Zeal sends no `Access-Control-*` header.

A `GET` to `/api/` that the browser says another site's page asked for (`Sec-Fetch-Site:
cross-site` or `same-site`) gets 403.

There is no allow-list of hosts. The proxy passes the browser's `Host` on, and a proxy that
rewrites it makes every sign-in fail with 403, so the mistake fails closed (the sign-in page says
so). A DNS-rebinding page can load the page and its files, which hold no data, but gets no
cookie and cannot sign in. Zeal reads no `X-Forwarded-For`, `-Proto` or `-Host`: the cookie's
form and the origin allowed come from `Host` and `Origin` alone, and Zeal decides nothing by a
client's address.

Failed sign-ins, the requests these checks refuse and those refused for their role are counted,
and logged at most once a minute, as `web: N failed sign-ins, R refused for their role, O refused
for their origin`. There is no lockout and no
delay: a 256-bit token cannot be guessed online, and a lockout would let anyone lock the admin
out.

## A hostname of its own

Serve Zeal at the root of a hostname that serves nothing else, such as `zeal.example.org`. Any
page on the same origin passes the Origin check, and `Path=/` sends the cookie to every app's
backend there. Zeal cannot be served under a path prefix.

## Reverse proxy

Zeal trusts the proxy to end TLS, to pass the browser's `Host` on, and to buffer request bodies,
so a slow client waits at the proxy rather than in one of Zeal's 64 connections.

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
    ssl_certificate     /etc/letsencrypt/live/zeal.example.org/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/zeal.example.org/privkey.pem;
    add_header Strict-Transport-Security "max-age=31536000" always;
    gzip on;
    gzip_types application/json;
    proxy_http_version 1.1;
    proxy_set_header Connection "";
    proxy_set_header Host $host;        # nginx sends 127.0.0.1:9901 otherwise, and every sign-in gets 403
    proxy_read_timeout 180s;            # apply_config waits for a stop, then a start
    proxy_max_temp_file_size 0;         # peer lists and logs never spill to the proxy's disk
    limit_conn zeal_conn 16;            # request bodies are buffered by default (proxy_request_buffering)
    limit_req_status 429;               # the sign-in page says "Too many sign-ins" for 429, not 503
    location = /api/v1/login { limit_req zone=zeal_login burst=5 nodelay; proxy_pass http://127.0.0.1:9901; }
    location / { proxy_pass http://127.0.0.1:9901; }
}
```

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
