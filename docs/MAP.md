# The map

The Peers page's map places the own nodes' peers and address books, and, while Network crawling
is on, reachable nodes and block origins, at 1° cells (about 110 km). This page covers where
those places come from.

## GeoIP

Zeal places an IP with DB-IP's IP to City Lite database, reduced to its own table of 1° cells and
countries ([`geo.rs`](../crates/launcher-core/src/geo.rs),
[`geo/table.rs`](../crates/launcher-core/src/geo/table.rs)). Every lookup reads that table on
this computer: no IP is sent to DB-IP or anyone else. An address that is not public (private,
loopback, link-local, documentation and the other special-purpose ranges) is never looked up.

**Source.** `https://download.db-ip.com/free/dbip-city-lite-YYYY-MM.csv.gz`, the CSV edition of
[IP to City Lite](https://db-ip.com/db/download/ip-to-city-lite). DB-IP publishes a month on its
1st, and its server keeps only this month's file and last month's. December 2026's file is
84.5 MB, and its table 41 MB. DB-IP calls Lite a subset "with reduced accuracy".

**Licence and attribution.** The database is licensed under
[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/), which asks for credit and a note of
the changes. The map card shows, on the desktop and the website alike:

> IP Geolocation by DB-IP (CC BY 4.0), reduced to 1° cells by Zeal · Land: Natural Earth

with "DB-IP" linked to <https://db-ip.com> and "CC BY 4.0" to the licence.

**When it is downloaded.** Only when asked: the first time the map is opened, and when an update
is asked for. Zeal makes no request in the background.

- An update tries this UTC month, then last month, and skips a month that is not newer than the
  table in use.
- A 404 for this month while last month's table is installed is "not yet published" (DB-IP
  publishes during the 1st), and that table stays in use.
- Once the clock's month is past the table's, the map offers the newer month, within the hour
  while Zeal keeps running; Zeal never fetches it on its own.

**The download.** HTTPS only, and no redirect may leave HTTPS. It is refused past 160 MiB,
whether the server declares that size or sends it, after 60 s with no byte, or after 30 minutes
in all. Its progress shows every second, and Cancel stops it and deletes the partial file. The
file is then decompressed and checked row by row ([SECURITY.md](SECURITY.md#untrusted-input)), in
a few seconds. A failure names its kind (network, not found, not yet published, too large,
invalid file, or disk), and the table in use stays.

**On disk.** `<app_local_data_dir>/zeal/geoip/` ([UNINSTALL.md](UNINSTALL.md)) holds public data
only, never a peer's address:

| File | What |
|---|---|
| `dbip-city-lite-YYYY-MM.zgeo` | The table in use, about 41 MB |
| `.download-YYYY-MM.csv.gz` | The download, while it runs and until its table is built |
| `.build-YYYY-MM.zgeo` | The table being built. It is synced, then renamed into place, so no table is written over or replaced while it is open |

After an update, the download and the older table are deleted. At start, Zeal deletes any
`.download-*` and `.build-*` file a quit or a crash left, and every table but the newest that
opens. With Zeal stopped, deleting the folder is safe: the map then asks to download again.
