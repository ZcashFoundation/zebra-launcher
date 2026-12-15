//! Zeal's HTTPS client, and the streaming save of a download under its caps: the releases task's
//! and the GeoIP actor's.

use std::{io, path::Path, time::Duration};

use reqwest_tls::{Client, Response};
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, time::Instant};

/// Why a download failed: its declared or streamed length passed the cap (in bytes), no byte came
/// for a while, the server's status or the network, or writing the file.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FetchError {
    #[error("over {} MiB", .0 >> 20)]
    TooLarge(u64),
    #[error("nothing arrived for {} s", .0.as_secs())]
    Stalled(Duration),
    #[error(transparent)]
    Http(#[from] reqwest_tls::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
}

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

/// `step`, a request or a read of its answer, unless nothing arrives for `stall`.
pub(crate) async fn unstalled<T>(
    stall: Duration,
    step: impl Future<Output = Result<T, reqwest_tls::Error>>,
) -> Result<T, FetchError> {
    let answer = tokio::time::timeout(stall, step)
        .await
        .map_err(|_| FetchError::Stalled(stall))?;
    answer.map_err(FetchError::Http)
}

/// Streams `response` to `file`, at most `max` bytes with no wait for a byte over `stall`,
/// giving `on_progress` the bytes done and the declared total at most once per `every`, and
/// returns its sha256.
pub(crate) async fn save(
    mut response: Response,
    file: &Path,
    max: u64,
    (stall, every): (Duration, Duration),
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<String, FetchError> {
    let total = response.content_length();
    if total.is_some_and(|total| total > max) {
        return Err(FetchError::TooLarge(max));
    }
    let mut out = tokio::fs::File::create(file).await?;
    let (mut hasher, mut done, mut told) = (Sha256::new(), 0u64, Instant::now());
    let mut next = async || tokio::time::timeout(stall, response.chunk()).await;
    while let Some(chunk) = next().await.map_err(|_| FetchError::Stalled(stall))?? {
        done = done.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if done > max {
            return Err(FetchError::TooLarge(max));
        }
        hasher.update(&chunk);
        out.write_all(&chunk).await?;
        if told.elapsed() >= every {
            told = Instant::now();
            on_progress(done, total);
        }
    }
    out.flush().await?;
    Ok(format!("{:x}", hasher.finalize()))
}
