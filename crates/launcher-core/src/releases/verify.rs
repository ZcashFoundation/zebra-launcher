//! The checks a downloaded release passes before Zeal unpacks its program: the signature over
//! the release's checksums (Zebra's with Sigstore, Zakura's with minisign), the one checksum line
//! that names the archive, and the one file taken out of the archive. Every input is untrusted,
//! so each is bounded, and anything that cannot be checked is refused.

use std::{
    fs,
    io::{self, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

use flate2::read::MultiGzDecoder;
use minisign_verify::{PublicKey, Signature};
use sigstore_verify::{
    Error as SigstoreError, IdentityMatcher, TransparencyLogError, VerificationPolicy, Verifier,
    trust_root::{SIGSTORE_PRODUCTION_TRUSTED_ROOT, TrustedRoot},
    types::Bundle,
};
use tar::EntryType;

/// Zakura's release key (zakura-core/zakura, docs/verify.md).
pub const ZAKURA_KEY: &str = "RWTZkHOmfhxdQf43RZJyOawUNvMSlbPH539O9Y2Sir/ZHTihqnSO1RZn";

/// The largest checksums file, signature or Sigstore bundle read. Zebra's bundle is about 10 KB.
pub const MAX_SIGNED: usize = 64 * 1024;

/// The most an archive may unpack to, its headers included. zebrad 7.3.0 is 90 MB.
pub const MAX_UNPACKED: u64 = 512 * 1024 * 1024;

/// GitHub Actions' OpenID issuer, which vouches for the workflow that signs Zebra's releases.
const GITHUB_ACTIONS: &str = "https://token.actions.githubusercontent.com";

/// GitHub's immutable repository and owner IDs for `ZcashFoundation/zebra`.
const ZEBRA_REPO_ID: &str = "205255683";
const ZFND_OWNER_ID: &str = "26173891";

#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    /// The release is not what it claims to be, or cannot be checked: it is never run.
    #[error("{0}")]
    Rejected(String),
    /// Verification could not complete because this computer's clock lags behind Sigstore's
    /// transparency log; retried later without blacklisting the release.
    #[error("{0}")]
    ClockSkew(String),
    /// Writing the program out failed on this computer.
    #[error("writing the program out: {0}")]
    Io(#[from] io::Error),
}

fn rejected(why: impl Into<String>) -> VerifyError {
    VerifyError::Rejected(why.into())
}

/// `bytes` as text, if it is no longer than [`MAX_SIGNED`].
fn bounded<'a>(what: &str, bytes: &'a [u8]) -> Result<&'a str, VerifyError> {
    if bytes.len() > MAX_SIGNED {
        return Err(rejected(format!(
            "{what} is over {} KiB",
            MAX_SIGNED / 1024
        )));
    }
    std::str::from_utf8(bytes).map_err(|_| rejected(format!("{what} is not text")))
}

/// Checks Zebra's `SHA256SUMS` against its `SHA256SUMS.sigstore.json`: signed by Zebra's release
/// workflow at `tag`, with a certificate that chains to Sigstore's production root (embedded in
/// Zeal, no TUF), its SCT and its transparency-log entry all verified. Returns the commit the
/// release was built from, when the certificate names it.
pub fn zebra_sums(sums: &[u8], bundle: &[u8], tag: &str) -> Result<Option<String>, VerifyError> {
    bounded("SHA256SUMS", sums)?;
    let bundle = Bundle::from_json(bounded("the Sigstore bundle", bundle)?)
        .map_err(|e| rejected(format!("the Sigstore bundle does not parse: {e}")))?;
    let verifier = TrustedRoot::from_json(SIGSTORE_PRODUCTION_TRUSTED_ROOT)
        .map_err(|e| e.to_string())
        .and_then(|root| Verifier::new(&root).map_err(|e| e.to_string()))
        .map_err(|e| rejected(format!("Sigstore's root does not load: {e}")))?;
    let identity = format!(
        "https://github.com/ZcashFoundation/zebra/.github/workflows/zfnd-release-binaries.yml@refs/tags/{tag}"
    );
    // `new` verifies the certificate chain, the SCT and the log; nothing is skipped.
    let policy = VerificationPolicy::new(IdentityMatcher::Uri(identity.clone()), GITHUB_ACTIONS);
    let result = verifier.verify(sums, &bundle, &policy).map_err(|e| {
        if is_clock_skew(&e) {
            return VerifyError::ClockSkew(format!(
                "this computer's clock appears behind Sigstore's transparency log ({e}); sync the system clock and retry"
            ));
        }
        let hint = match e {
            SigstoreError::Certificate(_) | SigstoreError::TransparencyLog(_) => {
                " (if Sigstore changed its keys, a newer Zeal knows them)"
            }
            _ => "",
        };
        rejected(format!("the Sigstore signature does not verify: {e}{hint}"))
    })?;
    // Fail closed: each check must say it ran, for this identity and issuer.
    let checked = result.certificate_verified()
        && result.sct_verified()
        && result.tlog_verified()
        && result.identity_policy_checked()
        && result.identity().map(|id| id.as_str()) == Some(identity.as_str())
        && result.issuer() == Some(GITHUB_ACTIONS);
    if !checked {
        return Err(rejected("the Sigstore signature was not fully checked"));
    }
    let Some(cert) = result.certificate() else {
        return Ok(None);
    };
    check_zebra_ci_claims(&cert.ci_claims)
}

/// Whether `err` is caused by the local wall clock lagging behind a valid transparency-log entry.
fn is_clock_skew(err: &SigstoreError) -> bool {
    matches!(
        err,
        SigstoreError::TransparencyLog(
            TransparencyLogError::IntegratedTimeInFuture { .. }
                | TransparencyLogError::LogKeyNotValidAt { .. }
        )
    )
}

/// Validates immutable CI claims on Zebra's Fulcio certificate (when present) and extracts a
/// normalized 40-character lowercase hex commit digest.
fn check_zebra_ci_claims(
    claims: &sigstore_verify::crypto::x509::FulcioCiClaims,
) -> Result<Option<String>, VerifyError> {
    if let Some(env) = claims.runner_environment.as_deref()
        && env != "github-hosted"
    {
        return Err(rejected(format!(
            "the Sigstore certificate is for runner {env:?}, not \"github-hosted\""
        )));
    }
    if let Some(repo_id) = claims.source_repository_identifier.as_deref()
        && repo_id != ZEBRA_REPO_ID
    {
        return Err(rejected(format!(
            "the Sigstore certificate is for repository ID {repo_id:?}, not Zebra's"
        )));
    }
    if let Some(owner_id) = claims.source_repository_owner_identifier.as_deref()
        && owner_id != ZFND_OWNER_ID
    {
        return Err(rejected(format!(
            "the Sigstore certificate is for owner ID {owner_id:?}, not ZcashFoundation's"
        )));
    }
    let raw = claims
        .source_repository_digest
        .as_deref()
        .or(claims.deprecated_github.workflow_sha.as_deref());
    match raw {
        None => Ok(None),
        Some(sha) if sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(Some(sha.to_ascii_lowercase()))
        }
        Some(bad) => Err(rejected(format!(
            "the Sigstore certificate names a malformed commit digest {bad:?}"
        ))),
    }
}

/// Checks Zakura's `SHA256SUMS.txt` against its `SHA256SUMS.txt.minisig`, made with `key` (the
/// product passes [`ZAKURA_KEY`]) for `tag`: the signed trusted comment must be
/// `zakura <tag> SHA256SUMS.txt`, so another release's checksums cannot be replayed.
pub fn zakura_sums(sums: &[u8], minisig: &[u8], key: &str, tag: &str) -> Result<(), VerifyError> {
    bounded("SHA256SUMS.txt", sums)?;
    let signature = Signature::decode(bounded("the minisign signature", minisig)?)
        .map_err(|e| rejected(format!("the minisign signature does not parse: {e}")))?;
    let key =
        PublicKey::from_base64(key).map_err(|e| rejected(format!("the minisign key: {e}")))?;
    // Not legacy: only a signature over the BLAKE2b hash, which minisign makes by default.
    key.verify(sums, &signature, false)
        .map_err(|e| rejected(format!("the minisign signature does not verify: {e}")))?;
    let expected = format!("zakura {tag} SHA256SUMS.txt");
    if signature.trusted_comment() != expected {
        return Err(rejected(format!(
            "the minisign signature is for {:?}, not {expected:?}",
            signature.trusted_comment()
        )));
    }
    Ok(())
}

/// The sha256, in lowercase hex, that `sums` (`sha256sum` output, `./` before a name or not) gives
/// for `asset`. Exactly one line may name it.
pub fn sum_of(sums: &[u8], asset: &str) -> Result<String, VerifyError> {
    let lines: Vec<&str> = bounded("the checksums", sums)?
        .lines()
        .filter_map(|line| {
            let (hash, rest) = line.split_once(' ')?;
            // `sha256sum` writes "<hash>  <name>", or "<hash> *<name>" in binary mode.
            let name = rest.strip_prefix([' ', '*'])?;
            (name.strip_prefix("./").unwrap_or(name) == asset).then_some(hash)
        })
        .collect();
    match lines.as_slice() {
        [hash] if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(hash.to_ascii_lowercase())
        }
        [_] => Err(rejected(format!("the checksum of {asset} is not a sha256"))),
        _ => Err(rejected(format!(
            "{} checksum lines name {asset}, not one",
            lines.len()
        ))),
    }
}

/// Takes the regular file `member` (`zebrad`, `bin/zakurad`) out of the gzipped tar `archive`
/// (all its gzip members, as `tar -xzf` reads them) into `dir`, under its file name, with mode 0755. Refused, with nothing left in `dir`: an
/// archive that holds a link, a device or a path outside itself, holds `member` twice or not as a
/// regular file, unpacks to more than [`MAX_UNPACKED`], or does not hold `member`.
pub fn extract(archive: impl Read, member: &str, dir: &Path) -> Result<PathBuf, VerifyError> {
    let name = Path::new(member)
        .file_name()
        .expect("member is a constant that names a file, such as zebrad or bin/zakurad");
    let out = dir.join(name);
    let mut created = false;
    match unpack(archive, member, &out, &mut created) {
        Ok(()) if created => Ok(out),
        Ok(()) => Err(rejected(format!("the archive holds no {member}"))),
        Err(e) => {
            if created {
                let _ = fs::remove_file(&out);
            }
            Err(e)
        }
    }
}

fn unpack(
    archive: impl Read,
    member: &str,
    out: &Path,
    created: &mut bool,
) -> Result<(), VerifyError> {
    let unreadable = |e: io::Error| rejected(format!("the archive does not read: {e}"));
    let too_big = || {
        let mib = MAX_UNPACKED / 1024 / 1024;
        rejected(format!("the archive unpacks to over {mib} MiB"))
    };
    // The bound covers what tar reads on its own too, such as a long name.
    // `ignore_zeros` keeps reading past a first member's 1024-byte zero EOF blocks so every gzip
    // member's CRC32/ISIZE trailer and any concatenated tar member after it are checked too.
    let mut archive = tar::Archive::new(MultiGzDecoder::new(archive).take(MAX_UNPACKED));
    archive.set_ignore_zeros(true);
    for entry in archive.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
        let path = entry.path().map_err(unreadable)?.into_owned();
        // Also bounds what a refusal below quotes.
        if path.as_os_str().len() > 4096 {
            return Err(rejected("the archive holds a path over 4 KiB"));
        }
        if !path
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
        {
            return Err(rejected(format!(
                "the archive holds {path:?}, outside itself"
            )));
        }
        let end = entry.raw_file_position().checked_add(entry.size());
        if end.is_none_or(|end| end > MAX_UNPACKED) {
            return Err(too_big());
        }
        let kind = entry.header().entry_type();
        let is_member = path
            .components()
            .filter(|part| *part != Component::CurDir)
            .eq(Path::new(member).components());
        match kind {
            EntryType::Regular if is_member && *created => {
                return Err(rejected(format!("the archive holds {member} twice")));
            }
            EntryType::Regular if is_member => {
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o755)
                    .open(out)?;
                *created = true;
                let mut buf = vec![0; 64 * 1024];
                let mut copied = 0u64;
                loop {
                    let read = entry.read(&mut buf).map_err(unreadable)?;
                    if read == 0 {
                        break;
                    }
                    file.write_all(&buf[..read])?;
                    // `read` is at most the buffer's 64 KiB, so it fits a u64.
                    copied = copied.saturating_add(read as u64);
                }
                if copied != entry.size() {
                    return Err(rejected(format!("{member} in the archive is cut short")));
                }
                // The umask may have narrowed the mode `open` asked for.
                file.set_permissions(fs::Permissions::from_mode(0o755))?;
            }
            EntryType::Regular | EntryType::Directory | EntryType::XGlobalHeader if !is_member => {}
            _ => {
                return Err(rejected(format!(
                    "the archive holds {path:?} as a {kind:?}, not a regular file"
                )));
            }
        }
    }
    // The bound falls between blocks, so tar takes it for the archive's end, leaving the rest
    // unread. Reaching it is refused: even a whole archive's second end block lies past it.
    if archive.into_inner().limit() == 0 {
        return Err(too_big());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/releases");

    fn fixture(name: &str) -> Vec<u8> {
        fs::read(Path::new(FIXTURES).join(name)).expect("the fixture is committed")
    }

    fn rejects<T: std::fmt::Debug>(result: Result<T, VerifyError>) -> String {
        match result {
            Err(VerifyError::Rejected(why)) => why,
            other => panic!("expected a rejection, got {other:?}"),
        }
    }

    #[test]
    fn zebras_signed_sums_verify_only_for_their_own_tag() {
        let sums = fixture("zebra-v7.3.0/SHA256SUMS");
        let bundle = fixture("zebra-v7.3.0/SHA256SUMS.sigstore.json");
        let commit = zebra_sums(&sums, &bundle, "v7.3.0").expect("v7.3.0's sums verify");
        assert_eq!(
            commit.as_deref(),
            Some("9dbdddd62cf305d36bfd1940189e03b3e9291d98")
        );

        let mut tampered = sums.clone();
        tampered[0] ^= 1;
        let why = rejects(zebra_sums(&tampered, &bundle, "v7.3.0"));
        assert!(why.contains("does not verify"), "{why}");

        let why = rejects(zebra_sums(&sums, &bundle, "v7.2.0"));
        assert!(why.contains("identity"), "{why}");

        // v7.2.0's bundle is good for v7.2.0's sums, and for nothing else.
        let other = fixture("zebra-v7.2.0/SHA256SUMS.sigstore.json");
        zebra_sums(&fixture("zebra-v7.2.0/SHA256SUMS"), &other, "v7.2.0")
            .expect("v7.2.0's sums verify");
        rejects(zebra_sums(&sums, &other, "v7.3.0"));
        rejects(zebra_sums(&sums, &other, "v7.2.0"));
    }

    #[test]
    fn zakuras_signed_sums_verify_only_with_its_key_for_their_own_tag() {
        let sums = fixture("zakura-v1.9.1/SHA256SUMS.txt");
        // The real release, with the key the product pins.
        let real = fixture("zakura-v1.9.1/SHA256SUMS.txt.minisig");
        zakura_sums(&sums, &real, ZAKURA_KEY, "v1.9.1").expect("Zakura v1.9.1 verifies");

        let pub_file = String::from_utf8(fixture("test-minisign.pub")).expect("text");
        let test_key = pub_file
            .lines()
            .nth(1)
            .expect("a minisign .pub has the key second");
        let good = fixture("zakura-v1.9.1/SHA256SUMS.txt.test.minisig");
        zakura_sums(&sums, &good, test_key, "v1.9.1").expect("the test key's signature verifies");

        let why = rejects(zakura_sums(&sums, &good, ZAKURA_KEY, "v1.9.1"));
        assert!(why.contains("does not verify"), "wrong key: {why}");

        // A good signature whose trusted comment names another release.
        let replay = fixture("zakura-v1.9.1/SHA256SUMS.txt.replay.minisig");
        let why = rejects(zakura_sums(&sums, &replay, test_key, "v1.9.1"));
        assert!(
            why.contains("zakura v1.9.0 SHA256SUMS.txt"),
            "replay: {why}"
        );
        rejects(zakura_sums(&sums, &real, ZAKURA_KEY, "v1.9.2"));
    }

    /// v7.3.0's bundle with its log entry's `integratedTime` moved to `to`.
    fn bundle_integrated_at(to: &str) -> Vec<u8> {
        let bundle = String::from_utf8(fixture("zebra-v7.3.0/SHA256SUMS.sigstore.json"))
            .expect("the bundle is text");
        let from = "\"integratedTime\":\"1796683112\"";
        assert!(bundle.contains(from), "the fixture's log entry time");
        bundle
            .replace(from, &format!("\"integratedTime\":\"{to}\""))
            .into_bytes()
    }

    #[test]
    fn a_bundle_over_the_bound_or_not_json_is_refused_before_it_is_parsed() {
        let sums = fixture("zebra-v7.3.0/SHA256SUMS");
        let why = rejects(zebra_sums(&sums, &vec![b' '; MAX_SIGNED + 1], "v7.3.0"));
        assert_eq!(why, "the Sigstore bundle is over 64 KiB");
        let why = rejects(zebra_sums(&vec![b'\n'; MAX_SIGNED + 1], b"{}", "v7.3.0"));
        assert_eq!(why, "SHA256SUMS is over 64 KiB");
        let why = rejects(zebra_sums(&sums, b"not json", "v7.3.0"));
        assert!(why.contains("does not parse"), "{why}");
    }

    /// A log entry time before any trusted Rekor key is reported as `LogKeyNotValidAt`, the
    /// error a clock behind a new log key also gives, so it is retried rather than rejected. A
    /// time in the far future fails the log's signature over it instead, and is rejected.
    #[test]
    fn a_log_key_not_valid_at_the_entry_time_is_clock_skew() {
        let sums = fixture("zebra-v7.3.0/SHA256SUMS");
        match zebra_sums(&sums, &bundle_integrated_at("1"), "v7.3.0") {
            Err(VerifyError::ClockSkew(why)) => {
                assert!(why.contains("sync the system clock"), "{why}")
            }
            other => panic!("expected clock skew, got {other:?}"),
        }
        let why = rejects(zebra_sums(
            &sums,
            &bundle_integrated_at("4102444800"),
            "v7.3.0",
        ));
        assert!(why.contains("does not verify"), "{why}");
    }

    #[test]
    fn only_a_late_entry_or_a_key_not_yet_valid_is_clock_skew() {
        let future = SigstoreError::TransparencyLog(TransparencyLogError::IntegratedTimeInFuture {
            time: Default::default(),
            now: Default::default(),
        });
        assert!(is_clock_skew(&future));
        let log_id = serde_json::from_str("\"AAAA\"").expect("a base64 log ID");
        let not_yet = SigstoreError::TransparencyLog(TransparencyLogError::LogKeyNotValidAt {
            log_id,
            time: Default::default(),
        });
        assert!(is_clock_skew(&not_yet));
        for other in [
            SigstoreError::TransparencyLog(TransparencyLogError::MissingInclusionPromise),
            SigstoreError::TransparencyLog(
                TransparencyLogError::IntegratedTimeOutsideCertificate {
                    time: Default::default(),
                    not_before: Default::default(),
                    not_after: Default::default(),
                },
            ),
            SigstoreError::TransparencyLog(TransparencyLogError::InclusionProof("bad".into())),
        ] {
            assert!(!is_clock_skew(&other), "{other:?}");
        }
    }

    const ZEBRA_COMMIT: &str = "9dbdddd62cf305d36bfd1940189e03b3e9291d98";

    /// The claims Zebra's release workflow's certificate carries.
    fn zebra_claims() -> sigstore_verify::crypto::x509::FulcioCiClaims {
        let mut claims = sigstore_verify::crypto::x509::FulcioCiClaims::default();
        claims.runner_environment = Some("github-hosted".into());
        claims.source_repository_identifier = Some(ZEBRA_REPO_ID.into());
        claims.source_repository_owner_identifier = Some(ZFND_OWNER_ID.into());
        claims.source_repository_digest = Some(ZEBRA_COMMIT.into());
        claims
    }

    #[test]
    fn zebras_ci_claims_are_accepted_and_their_commit_normalised() {
        assert_eq!(
            check_zebra_ci_claims(&zebra_claims()).expect("Zebra's claims"),
            Some(ZEBRA_COMMIT.into())
        );
        let mut upper = zebra_claims();
        upper.source_repository_digest = Some(ZEBRA_COMMIT.to_ascii_uppercase());
        assert_eq!(
            check_zebra_ci_claims(&upper).expect("an uppercase digest"),
            Some(ZEBRA_COMMIT.into())
        );
        // An older certificate names the commit only in the deprecated GitHub claim.
        let mut deprecated = zebra_claims();
        deprecated.source_repository_digest = None;
        deprecated.deprecated_github.workflow_sha = Some(ZEBRA_COMMIT.into());
        assert_eq!(
            check_zebra_ci_claims(&deprecated).expect("the deprecated claim"),
            Some(ZEBRA_COMMIT.into())
        );
        // Claims a certificate does not carry are not checked, and no commit is named.
        let none = sigstore_verify::crypto::x509::FulcioCiClaims::default();
        assert_eq!(check_zebra_ci_claims(&none).expect("no claims"), None);
    }

    #[test]
    fn a_certificate_from_another_runner_repository_or_owner_or_a_bad_commit_is_refused() {
        type Claims = sigstore_verify::crypto::x509::FulcioCiClaims;
        type Change = fn(&mut Claims);
        let cases: [(Change, &str); 7] = [
            (
                |c| c.runner_environment = Some("self-hosted".into()),
                "runner \"self-hosted\", not \"github-hosted\"",
            ),
            (
                |c| c.source_repository_identifier = Some("1".into()),
                "repository ID \"1\", not Zebra's",
            ),
            (
                |c| c.source_repository_owner_identifier = Some("2".into()),
                "owner ID \"2\", not ZcashFoundation's",
            ),
            (
                |c| c.source_repository_digest = Some(ZEBRA_COMMIT[..39].into()),
                "malformed commit digest",
            ),
            (
                |c| c.source_repository_digest = Some(format!("{ZEBRA_COMMIT}0")),
                "malformed commit digest",
            ),
            (
                |c| c.source_repository_digest = Some(format!("{}g", &ZEBRA_COMMIT[..39])),
                "malformed commit digest",
            ),
            // The current claim wins over the deprecated one, even when only it is bad.
            (
                |c| {
                    c.source_repository_digest = Some("main".into());
                    c.deprecated_github.workflow_sha = Some(ZEBRA_COMMIT.into());
                },
                "malformed commit digest \"main\"",
            ),
        ];
        for (change, expected) in cases {
            let mut claims = zebra_claims();
            change(&mut claims);
            let why = rejects(check_zebra_ci_claims(&claims));
            assert!(why.contains(expected), "{expected}: {why}");
        }
    }

    #[test]
    fn exactly_one_checksum_line_names_the_asset() {
        let zebra = fixture("zebra-v7.3.0/SHA256SUMS");
        assert_eq!(
            sum_of(&zebra, "zebrad-7.3.0-x86_64-unknown-linux-gnu.tar.gz").expect("one line"),
            "8168c74e027e40c4fceb446802227829b567678315ff72518997dfce9278c4ce"
        );
        // Zakura's names start with `./`.
        let zakura = fixture("zakura-v1.9.1/SHA256SUMS.txt");
        assert_eq!(
            sum_of(&zakura, "zakurad-v1.9.1-linux-x86_64.tar.gz").expect("one line"),
            "1b6b62f65615459a773645720b250da8520ecec2f1f643672dda5e42fb749399"
        );

        let why = rejects(sum_of(
            &zebra,
            "zebrad-7.2.0-x86_64-unknown-linux-gnu.tar.gz",
        ));
        assert!(why.starts_with("0 checksum lines"), "{why}");
        let text = String::from_utf8(zebra.clone()).expect("text");
        let twice = format!("{text}{}\n", text.lines().nth(1).expect("the x86_64 line"));
        let why = rejects(sum_of(
            twice.as_bytes(),
            "zebrad-7.3.0-x86_64-unknown-linux-gnu.tar.gz",
        ));
        assert!(why.starts_with("2 checksum lines"), "{why}");
        rejects(sum_of(&vec![b'\n'; MAX_SIGNED + 1], "zebrad"));
    }

    /// One tar entry: a GNU header written byte by byte, so it can hold what `tar::Builder`
    /// refuses to write, then the data padded to a block.
    fn entry(path: &str, kind: EntryType, data: &[u8], size: u64) -> Vec<u8> {
        let mut header = tar::Header::new_gnu();
        let old = header.as_old_mut();
        old.name[..path.len()].copy_from_slice(path.as_bytes());
        if kind.is_symlink() || kind.is_hard_link() {
            old.linkname[..4].copy_from_slice(b"/etc");
        }
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(size);
        header.set_cksum();
        let mut bytes = header.as_bytes().to_vec();
        bytes.extend_from_slice(data);
        bytes.resize(bytes.len().div_ceil(512) * 512, 0);
        bytes
    }

    fn file(path: &str, data: &[u8]) -> Vec<u8> {
        // A usize fits a u64 on every host Zeal builds for.
        entry(path, EntryType::Regular, data, data.len() as u64)
    }

    /// `bytes` as one gzip member.
    fn gz(bytes: &[u8]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(bytes).expect("writes to a Vec");
        gz.finish().expect("writes to a Vec")
    }

    fn tarball(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut tar = entries.concat();
        tar.extend_from_slice(&[0; 1024]);
        gz(&tar)
    }

    /// A good zebrad, then a file of zeros that ends exactly at [`MAX_UNPACKED`], then a symbolic
    /// link named zebrad. Cheap to build: the zeros are copies of one small gzip member.
    fn filled_to_the_bound() -> Vec<u8> {
        const MIB: usize = 1024 * 1024;
        // zebrad's header and data block, then the filler's header.
        let filler = MAX_UNPACKED - 3 * 512;
        let mut head = [good(), entry("filler", EntryType::Regular, b"", filler)].concat();
        head.resize(MIB, 0);
        let mut archive = gz(&head);
        let zeros = gz(&vec![0; MIB]);
        for _ in 1..MAX_UNPACKED / 1024 / 1024 {
            archive.extend_from_slice(&zeros);
        }
        archive.extend(tarball(&[entry("zebrad", EntryType::Symlink, b"", 0)]));
        archive
    }

    fn good() -> Vec<u8> {
        file("zebrad", b"x")
    }

    #[test]
    fn only_the_named_regular_file_is_extracted() {
        let outer = tempfile::tempdir().expect("temp dir");
        let dir = outer.path().join("tmp");
        fs::create_dir(&dir).expect("temp dir");

        let zebra = tarball(&[
            file("zebrad", b"zebrad 7.3.0"),
            file("README.md", b"read me"),
        ]);
        let path = extract(zebra.as_slice(), "zebrad", &dir).expect("zebrad is extracted");
        assert_eq!(path, dir.join("zebrad"));
        assert_eq!(fs::read(&path).expect("written"), b"zebrad 7.3.0");
        let mode = fs::metadata(&path).expect("written").permissions().mode();
        assert_eq!(mode & 0o7777, 0o755);
        fs::remove_file(&path).expect("written");

        let zakura = tarball(&[file("./bin/zakurad", b"zakurad v1.9.1")]);
        let path = extract(zakura.as_slice(), "bin/zakurad", &dir).expect("zakurad is extracted");
        assert_eq!(fs::read(&path).expect("written"), b"zakurad v1.9.1");
        fs::remove_file(&path).expect("written");

        // Each beside a good zebrad where it can be, so only its own rule refuses the archive.
        let refused = [
            (
                tarball(&[entry("zebrad", EntryType::Symlink, b"", 0)]),
                "as a Symlink",
            ),
            (
                tarball(&[good(), entry("LICENSE", EntryType::Link, b"", 0)]),
                "as a Link",
            ),
            (
                tarball(&[good(), file("../zebrad", b"x")]),
                "\"../zebrad\", outside",
            ),
            (
                tarball(&[good(), file("/tmp/zebrad", b"x")]),
                "\"/tmp/zebrad\", outside",
            ),
            (tarball(&[good(), file("./zebrad", b"y")]), "zebrad twice"),
            // A second gzip member, which `tar -xzf` / `tar -ixzf` unpacks after the first.
            (
                [gz(&good()), tarball(&[file("zebrad", b"y")])].concat(),
                "zebrad twice",
            ),
            (
                [tarball(&[good()]), tarball(&[file("zebrad", b"y")])].concat(),
                "zebrad twice",
            ),
            (
                {
                    let mut bad_crc = tarball(&[good()]);
                    let last = bad_crc.len() - 5;
                    bad_crc[last] ^= 0xff;
                    bad_crc
                },
                "does not read",
            ),
            (
                tarball(&[entry("zebrad", EntryType::Regular, b"", MAX_UNPACKED)]),
                "over 512 MiB",
            ),
            (filled_to_the_bound(), "over 512 MiB"),
            (
                tarball(&[file("zebra", b"x"), file("bin/zebrad", b"x")]),
                "holds no zebrad",
            ),
        ];
        for (archive, expected) in refused {
            let why = rejects(extract(archive.as_slice(), "zebrad", &dir));
            assert!(why.contains(expected), "{expected}: {why}");
            let left: Vec<_> = fs::read_dir(outer.path())
                .expect("temp dir")
                .map(|e| e.expect("listed").path())
                .collect();
            assert_eq!(left, std::slice::from_ref(&dir), "{why}");
            assert_eq!(fs::read_dir(&dir).expect("temp dir").count(), 0, "{why}");
        }
    }
}
