# Release verification fixtures

For `src/releases/verify.rs`. Downloaded 2026-12-11 from the projects' GitHub releases, unchanged:

- `zebra-v7.3.0/`, `zebra-v7.2.0/`: `SHA256SUMS` and `SHA256SUMS.sigstore.json` of
  ZcashFoundation/zebra's v7.3.0 and v7.2.0 releases (keyless, signed by
  `zfnd-release-binaries.yml` at each tag; v7.3.0 built from commit
  `9dbdddd62cf305d36bfd1940189e03b3e9291d98`).
- `zakura-v1.9.1/SHA256SUMS.txt` and `SHA256SUMS.txt.minisig`: zakura-core/zakura's v1.9.1
  release, signed with Zakura's release key (`ZAKURA_KEY`).

Made for the tests:

- `test-minisign.key` and `test-minisign.pub`: a minisign keypair for tests only, the secret
  key unencrypted (minisign's `-W` format, no password). Never trust it.
- `zakura-v1.9.1/SHA256SUMS.txt.test.minisig`: that `SHA256SUMS.txt` signed with the test key
  and the trusted comment `zakura v1.9.1 SHA256SUMS.txt`.
- `zakura-v1.9.1/SHA256SUMS.txt.replay.minisig`: the same file signed with the test key and
  the trusted comment `zakura v1.9.0 SHA256SUMS.txt`, as another release's signature.

- `fake-zakura-v1.9.1/`, for `tests/releases.rs`'s fake release server: a tarball (Python's
  `tarfile` and `gzip`, mtime 0) holding `./bin/zakurad`, a script that answers `--version`
  with `zakurad 1.9.1` and otherwise prints `fake zakurad v1.9.1 runs` and executes
  `$FAKE_ZAKURAD` with its arguments (the tests' fake-zebrad); the `SHA256SUMS.txt` that names
  it for both architectures; and that file signed with the test key and the trusted comment
  `zakura v1.9.1 SHA256SUMS.txt`.
- `fake-zakura-v1.9.1-cannot-run/` and `fake-zakura-v1.9.1-other-version/`: made the same
  way, signed the same way, with a `./bin/zakurad` whose `--version` fails as a binary
  linked against a newer glibc does (stderr, exit 1), or answers `zakurad 1.9.0`.

To sign again: `minisign -S -s test-minisign.key -m SHA256SUMS.txt -x <out> -t '<comment>'`.
