//! The checks an `/api` request passes before its session is looked up (docs/WEB.md, "Origin
//! and Host"): one that may change something comes from a page of this site, as JSON, and no
//! other site's page reads. `X-Forwarded-*` is never read.

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use hyper::{HeaderMap, StatusCode, header, header::HeaderValue};

/// A refusal's status and fixed body.
pub type Refusal = (StatusCode, &'static [u8]);

const REFUSED: Refusal = (StatusCode::FORBIDDEN, b"refused: not from this site's page");

/// Whether a request to `host` may go on. A GET only when the browser does not say another
/// site's page asked. Any other: `Ok(true)` from an https page of `host`, `Ok(false)` from an
/// http page of a `loopback` one, both lowercased, with no other `Sec-Fetch-Site` than
/// `same-origin`, and as JSON (else 415).
pub fn check(headers: &HeaderMap, get: bool, host: &str, loopback: bool) -> Result<bool, Refusal> {
    let lower = |value: &HeaderValue| value.as_bytes().to_ascii_lowercase();
    let site = headers.get("sec-fetch-site").map(lower);
    if get {
        let other = matches!(site.as_deref(), Some(b"cross-site" | b"same-site"));
        return if other { Err(REFUSED) } else { Ok(false) };
    }
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let origin = origins
        .next()
        .filter(|_| origins.next().is_none())
        .map(lower);
    let page = |scheme| {
        Some(
            format!("{scheme}://{host}")
                .to_ascii_lowercase()
                .into_bytes(),
        )
    };
    let secure = match origin {
        _ if site.is_some_and(|site| site != b"same-origin") => return Err(REFUSED),
        origin if origin == page("https") => true,
        origin if loopback && origin == page("http") => false,
        _ => return Err(REFUSED),
    };
    let kind = headers
        .get(header::CONTENT_TYPE)
        .map_or(&b""[..], HeaderValue::as_bytes);
    let kind = kind.split(|&byte| byte == b';').next().unwrap_or_default();
    match kind.trim_ascii().eq_ignore_ascii_case(b"application/json") {
        true => Ok(secure),
        false => Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            b"send Content-Type: application/json",
        )),
    }
}

/// The sign-ins and requests refused since the last minute's line: a flood writes one line a
/// minute. A count that wraps past 2^32 in a minute only says less.
#[derive(Default)]
pub struct Counts {
    pub failed: AtomicU32,
    pub role: AtomicU32,
    /// Refused by [`check`].
    pub origin: AtomicU32,
}

impl Counts {
    /// Logs the counts in one line, unless all are 0, and starts them again.
    pub fn log(&self) {
        let [failed, role, origin] =
            [&self.failed, &self.role, &self.origin].map(|count| count.swap(0, Relaxed));
        if failed > 0 || role > 0 || origin > 0 {
            tracing::warn!(
                "web: {failed} failed sign-ins, {role} refused for their role, {origin} refused \
                 for their origin"
            );
        }
    }
}
