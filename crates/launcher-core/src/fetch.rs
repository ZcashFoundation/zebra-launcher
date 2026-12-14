//! The HTTPS client and the streaming download of the releases task.

use std::{path::Path, time::Duration};

use reqwest_tls::{Client, Response};
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, time::Instant};

use crate::releases::{PROGRESS_EVERY, ReleaseError, failed};

/// Zeal's HTTPS client: rustls with ring, the user agent `zeal` and a 30 s connect timeout.
pub(crate) fn client(https_only: bool) -> Result<Client, String> {
    // reqwest's rustls comes without a provider: ring, as Tauri's updater installs it. Only
    // the first install in the process takes.
    let _ = rustls::crypto::ring::default_provider().install_default();
    Client::builder()
        .user_agent("zeal")
        // Production endpoints are HTTPS, so no redirect may leave it.
        .https_only(https_only)
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(|err| format!("HTTPS is not available: {err}"))
}

/// Streams `response` to `file`, at most `max` bytes, giving `on_progress` the bytes done and
/// the declared total, and returns its sha256.
pub(crate) async fn save(
    mut response: Response,
    file: &Path,
    max: u64,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<String, ReleaseError> {
    let over = || ReleaseError::Failed(format!("the archive is over {} MiB", max >> 20));
    let total = response.content_length();
    if total.is_some_and(|total| total > max) {
        return Err(over());
    }
    let mut out = tokio::fs::File::create(file).await?;
    let (mut hasher, mut done, mut told) = (Sha256::new(), 0u64, Instant::now());
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        done = done.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if done > max {
            return Err(over());
        }
        hasher.update(&chunk);
        out.write_all(&chunk).await?;
        if told.elapsed() >= PROGRESS_EVERY {
            told = Instant::now();
            on_progress(done, total);
        }
    }
    out.flush().await?;
    Ok(format!("{:x}", hasher.finalize()))
}
