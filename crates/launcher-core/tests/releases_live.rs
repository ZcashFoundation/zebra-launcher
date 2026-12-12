//! The newest Zebra and Zakura releases in Zeal's window, downloaded from GitHub and verified
//! by the releases task as Zeal verifies them: Zebra's checksums with the Sigstore root built
//! into Zeal, Zakura's with its pinned minisign key. Zeal fails closed when Sigstore rotates
//! its root or Zakura its key, so the weekly `.github/workflows/releases-verify.yml` runs this
//! to see that before users do (docs/DEVELOPMENT.md, Live release verification).
//!
//! Ignored by default: it needs the network and downloads about 100 MB. By hand:
//!
//! ```sh
//! cargo test -p launcher-core --test releases_live -- --ignored --nocapture
//! ```
//!
//! `GITHUB_TOKEN`, when set, authenticates the test's own listing: GitHub allows 60
//! unauthenticated API requests an hour per address, which CI runners share.

#![cfg(target_os = "linux")]

use std::{
    collections::BTreeSet,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use launcher_core::{
    paths::Paths,
    releases::{self, GhRelease, KEEP, MAX_AGE_DAYS, ReleasesConfig},
};
use reqwest_tls::{Client, header::ACCEPT};

/// One release's download, verification and unpacking, on a slow runner.
const FETCH_LIMIT: Duration = Duration::from_secs(20 * 60);
/// The largest release list read, as the releases task reads it.
const MAX_LIST: usize = 16 * 1024 * 1024;

/// The releases of `repo`, as the releases task lists them.
async fn list(client: &Client, repo: &str) -> Result<Vec<GhRelease>, String> {
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=100");
    let mut request = (client.get(url))
        .header(ACCEPT, "application/vnd.github+json")
        .timeout(Duration::from_secs(60));
    if let Some(token) = std::env::var("GITHUB_TOKEN").ok().filter(|t| !t.is_empty()) {
        request = request.bearer_auth(token);
    }
    let mut response = (request.send().await)
        .and_then(|response| response.error_for_status())
        .map_err(|err| format!("the list was not fetched: {err}"))?;
    let mut body = Vec::new();
    while let Some(chunk) = (response.chunk().await).map_err(|err| err.to_string())? {
        if body.len().saturating_add(chunk.len()) > MAX_LIST {
            return Err(format!("the list is over {} MiB", MAX_LIST >> 20));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|err| format!("the list does not parse: {err}"))
}

#[tokio::test]
#[ignore = "downloads the newest Zebra and Zakura releases from GitHub"]
async fn the_newest_releases_verify() {
    let root = tempfile::tempdir().expect("a temporary folder");
    let config = ReleasesConfig::new(&Paths::under(root.path()));
    let sources = config.sources.clone();
    // Installs rustls's ring provider, which the client below needs too.
    let handle = releases::spawn(config);
    let client = (Client::builder().user_agent("zeal-releases-verify"))
        .https_only(true)
        .build()
        .expect("the releases task installed a TLS provider");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs();

    // Both kinds are tried before failing, so one cannot hide the other.
    let mut failures = Vec::new();
    for (kind, source) in sources {
        let name = kind.label();
        let window = match list(&client, source.repo).await {
            Ok(releases) => releases::window(&releases, now, KEEP, MAX_AGE_DAYS, &BTreeSet::new()),
            Err(why) => {
                failures.push(format!("{name} ({}): {why}", source.repo));
                continue;
            }
        };
        println!("{name}: Zeal's window is {window:?}");
        if window.is_empty() {
            failures.push(format!(
                "{name} ({}): no vX.Y.Z release published in the last {MAX_AGE_DAYS} days, so \
                 Zeal offers none to download",
                source.repo
            ));
            continue;
        }
        for tag in &window {
            match tokio::time::timeout(FETCH_LIMIT, handle.fetch(kind, tag)).await {
                Ok(Ok(program)) => match releases::verified(&program) {
                    Ok(Some(verified)) => println!(
                        "{name} {tag}: verified; program sha256 {}, commit {:?}",
                        verified.sha256, verified.commit
                    ),
                    other => failures.push(format!(
                        "{name} {tag}: the kept program is not the file verified: {other:?}"
                    )),
                },
                Ok(Err(err)) => failures.push(format!("{name} {tag}: {err:?}")),
                Err(_) => failures.push(format!(
                    "{name} {tag}: not verified within {} min",
                    FETCH_LIMIT.as_secs() / 60
                )),
            }
        }
    }
    assert!(
        failures.is_empty(),
        "Zeal cannot verify the newest releases. A Rejected one means Sigstore's root or \
         Zakura's key may have changed, and Zeal needs a release that knows the new one:\n{}",
        failures.join("\n")
    );
}
