# Fixtures

Captured from `zebrad 7.0.0-rc.0` (git `ad6528b`, release build with
`default-release-binaries`) on Linux, 2026-10-23:

- `zebrad-7.0.0-regtest-start-shutdown.stdout.log`: `zebrad -c regtest.toml start`
  with RPC on `127.0.0.1:0` and metrics on `127.0.0.1:19999`, stopped with
  `SIGTERM` after 20 s. Exit code 0. Paths are scrubbed to `<DATA_DIR>`.
- `zebrad-7.0.0-config-error.stderr.log`: `[rpc] bogus = 1`. Exit code 1, empty stdout.
- `zebrad-7.0.0-missing-config.stderr.log`: `-c does-not-exist.toml`. Exit code 1.
- `zebrad-7.0.0-db-locked.stderr.log`: second instance on the same `state.cache_dir`.
  Panic, exit code 134 (`SIGABRT`, release builds use `panic = "abort"`).
- `zebrad-7.0.0-port-in-use.stderr.log`: metrics port already bound. Panic, exit 134.

Captured from the same `zebrad 7.0.0-rc.0` (git `ad6528b`) on Linux, 2026-10-28:

- `zebrad-7.0.0-metrics.txt`: `GET /metrics` on the configured
  `metrics.endpoint_addr`, 20 s after `Opened RPC endpoint` on Regtest with every
  listener on loopback and the state in a temporary directory; exit code 0 on
  `SIGTERM` afterwards. 57 families: `# TYPE` lines only (no `# HELP`), gauges
  with labels (`zcash_net_peers{network="regtest"}`), a `NaN` gauge, and one
  `summary` (zebrad's exporter renders its histograms as summaries, so there
  are no `_bucket` samples). `fake-zebrad` serves this file on its metrics
  endpoint.

Captured from `zebrad 7.0.0` (git `e8db87e`, the release tarball
`zebrad-7.0.0-x86_64-unknown-linux-gnu.tar.gz`, its sha256 checked against the
release's `SHA256SUMS` by hand, without the cosign signature) on Linux,
2026-11-03, on Regtest with every listener on loopback and
`ZEBRA_TRACING__USE_COLOR=false`:

- `zebrad-7.0.0-lightwalletd-port-in-use.stdout.log`: with
  `rpc.lightwalletd_listen_addr = "127.0.0.1:39067"` and that address already
  bound by another process. zebrad logs `shutting down Zebra due to an error
  error=Address already in use (os error 98)` at ERROR on stdout and exits 1;
  no panic, empty stderr.

Captured from `zebrad 8.0.0` (git `55fd7f7`, the bundled release: the tarball
`zebrad-8.0.0-x86_64-unknown-linux-gnu.tar.gz`, its sha256 checked against the
release's `SHA256SUMS`, and that file against the copy on the release page) on Linux,
2026-12-16, on Regtest with every listener on loopback, the state in a temporary
directory and `ZEBRA_TRACING__USE_COLOR=false`:

- `zebrad-8.0.0-generate.toml`: `zebrad generate -o` output. The configuration form's
  schema is checked against it.
- `zebrad-8.0.0-db-locked.stderr.log`: a second instance on the same
  `state.cache_dir`. Panic, exit code 134. Since 7.1.0 the message says the database
  "is locked by another process" instead of "Database likely already open"; 8.0.0's
  database is `v30`. Paths are scrubbed to `<DATA_DIR>`.
- `zebrad-8.0.0-metrics.txt`: `GET /metrics` 20 s after `Opened RPC endpoint`, then
  `SIGTERM`, exit code 0. 75 families, each with `# HELP` and `# TYPE` lines: the
  57 of the 7.0.0 page and 18 more, among them two histograms with `_bucket` samples
  (`state_block_writer_phase_duration_seconds`, `mempool_expiry_duration_seconds`),
  the `process_*` metrics, the batch verifiers' `*_invalid` counters and the NU8
  lockbox's `state_finalized_value_pool_fdldf`. `zebrad_build_info` has a `commit`
  label.

The 7.0.0 captures stay. A node can run an older zebrad as a release or a picked file,
so the detectors must still read 7.0.0's wording (`zebrad-7.0.0-db-locked`), and the
parser its summaries without `# HELP` lines (`zebrad-7.0.0-metrics.txt`, which
`fake-zebrad` serves). For the config-error, missing-config, metrics port-in-use,
lightwalletd port-in-use and Regtest start captures, 8.0.0 prints the same lines the
tests pin (checked 2026-12-16), so they were not captured again.

Re-capture when the pinned zebrad changes log wording; the parser tests pin
the exact lines the supervisor relies on.

Captured from `zebrad 7.2.0` (git `d4f8d4c`, the release tarball, its sha256 checked against the
release's `SHA256SUMS`) on Linux, 2026-12-15, on Mainnet with an ephemeral state, no peer cache
file and every listener on loopback, 150 s after its start:

- `zebrad-7.2.0-handshakes.txt`: two families of its `GET /metrics` page, as they were, and
  nothing else of it: `zcash_net_peer_handshake_failures_total{reason}` and
  `zcash_net_peer_handshake_duration_seconds{result}`, which 7.2.0 exports as a histogram with
  `_bucket` samples. Their labels hold no address. The metrics poller's tests append it to the
  7.0.0 page above.

Captured from `zebrad 8.0.0` (git `55fd7f7`, the release tarball
`zebrad-8.0.0-x86_64-unknown-linux-gnu.tar.gz`, its sha256 checked against the
release's `SHA256SUMS` by hand, without the cosign signature) on Linux,
2026-12-16, on Regtest with an ephemeral state, RPC on loopback without a
cookie and `mining.miner_address` set, after `generate 5`. Each file is the
whole JSON-RPC answer as it came, and none holds an address:

- `zebrad-8.0.0-getbestblockheightandhash.json`: `{"height":5,"hash":[65,30,…]}`,
  the hash as 32 numbers, its bytes in internal order (zebrad 7.0.0 answers the
  same way).
- `zebrad-8.0.0-getblockhash.json`: `getblockhash 5`, the same hash in hex, in
  display order (the numbers reversed).
- `zebrad-8.0.0-getblock-1.json`: `getblock <that hash> 1`, with the `size`,
  `nTx` and `previousblockhash` perf reads.

`rpc.rs`'s `zebrads_best_block_matches_its_getblock` reads them as the perf
prober does ([PERF.md](../../../../docs/PERF.md#the-prober)).

Written by hand, not captured, from the metric names in the Zakura source
(`zakura-src-main`: `zakura-state/src/service/finalized_state/disk_db.rs`,
`zakura-network/src/protocol/external/codec.rs`, `zakura-quic/src/driver/connection.rs`,
`zakura-network/src/address_book.rs`, `zakura-network/src/zakura/handler.rs`, and
`zakura-state/src/service/finalized_state/zakura_db.rs` at v1.9.1),
in the exporter's format of the zebrad page above:

- `zakura-metrics.txt`: a Zakura page's `zakura_state_rocksdb_*` gauges, its
  `zakura_state_static_files_total_disk_size_bytes` gauge (1.9.1), its TCP
  `zcash_net_{in,out}_bytes_total` and its QUIC `zakura_quic_bytes_{received,sent}`
  counters, its address book's unlabelled `candidate_set_*` gauges and its
  `zakura_p2p_conn_active` gauge, its TCP handshakes' `zcash_net_peer_handshake_failures_total{reason}`
  and `zcash_net_peer_handshake_duration_seconds{result}` (`zakura-network/src/peer/handshake.rs`;
  a summary, as its exporter writes histograms; its handshake values are round placeholders, not
  measurements, and say nothing of Zakura's handshakes beside zebrad's), with a few families Zeal
  keeps from zebrad's page. `fake-zebrad` serves it
  with `FAKE_ZEBRAD_IMPL=zakura`. Replace it with a captured page once a Zakura node runs
  in Zeal.

Generated, not captured: `perf-golden.json`, written once by `scripts/perf-golden.py` with the
statistics of zebra-perf-stats 37662c3e38 (`dashboard.py`, `report.py`, `workload.py`; Python
3.12) over 3,000 seeded blocks for two nodes. launcher-types' `perf/stats.rs` tests match it to 1e-9, and its
texts exactly ([PERF.md](../../../../docs/PERF.md#statistics)). The seed makes a rerun write the
same file.
