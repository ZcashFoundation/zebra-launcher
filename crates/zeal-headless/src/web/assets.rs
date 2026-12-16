//! The UI's files, which build.rs embeds (src/web/embed.rs), and the headers on every answer
//! the website makes.

use http_body_util::Full;
use hyper::header::{HeaderMap, HeaderName};
use hyper::{Request, Response, StatusCode, body::Bytes, header};
use launcher_core::http::Answer;

/// A file of the UI, served at `path`. A `gzip` body is served only to a client that takes it.
pub struct Asset {
    pub path: &'static str,
    pub mime: &'static str,
    pub body: &'static [u8],
    pub etag: &'static str,
    pub gzip: bool,
    pub cache: &'static str,
}

/// A UI as embedded: its build id (`None` for the placeholder page), its CSP and its files.
pub struct Assets {
    pub build: Option<&'static str>,
    pub csp: &'static str,
    pub list: &'static [Asset],
}

/// The UI build.rs embedded.
pub static EMBEDDED: Assets = include!(concat!(env!("OUT_DIR"), "/assets.rs"));

impl Assets {
    /// An answer of `status` with `body`, plain text unless `headers` give another type, with
    /// `headers`, the CSP and the other headers every answer has.
    pub fn answer(&self, status: StatusCode, body: &'static [u8], headers: Headers) -> Answer {
        let mut answer = Response::new(Full::new(Bytes::from_static(body)));
        *answer.status_mut() = status;
        let (name, all) = (HeaderName::from_static, answer.headers_mut());
        let every = [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CONTENT_SECURITY_POLICY, self.csp),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (name("cross-origin-opener-policy"), "same-origin"),
            (name("cross-origin-resource-policy"), "same-origin"),
        ];
        for (named, value) in every.iter().chain(headers) {
            all.insert(named, header::HeaderValue::from_static(value));
        }
        answer
    }

    /// The file at `path`, `/` being the index, as `request` asks for it, or `None`: 406 for a
    /// gzip file without `Accept-Encoding: gzip`, and 304 for a matching `If-None-Match`.
    pub fn serve<B>(&self, path: &str, request: &Request<B>) -> Option<Answer> {
        let path = if path == "/" { "/index.html" } else { path };
        let asset = self.list.iter().find(|asset| asset.path == path)?;
        let (asked, vary) = (request.headers(), (header::VARY, "accept-encoding"));
        let gzip = |coding: &str| coding.split(';').next().map(str::trim) == Some("gzip");
        if asset.gzip && !any(asked, header::ACCEPT_ENCODING, gzip) {
            let refused = b"send Accept-Encoding: gzip";
            return Some(self.answer(StatusCode::NOT_ACCEPTABLE, refused, &[vary]));
        }
        let fresh = |tag: &str| tag == "*" || tag.trim_start_matches("W/") == asset.etag;
        let (status, body) = match any(asked, header::IF_NONE_MATCH, fresh) {
            true => (StatusCode::NOT_MODIFIED, &b""[..]),
            false => (StatusCode::OK, asset.body),
        };
        let mut headers = vec![
            (header::CONTENT_TYPE, asset.mime),
            (header::ETAG, asset.etag),
            (header::CACHE_CONTROL, asset.cache),
        ];
        if asset.gzip {
            headers.extend([(header::CONTENT_ENCODING, "gzip"), vary]);
        }
        Some(self.answer(status, body, &headers))
    }
}

/// Headers an answer adds, or sets in place of the ones every answer has.
pub type Headers<'a> = &'a [(HeaderName, &'static str)];

/// Whether an item of the comma-separated `name` headers is `wanted`.
fn any(headers: &HeaderMap, name: HeaderName, wanted: impl Fn(&str) -> bool) -> bool {
    let values = headers.get_all(name).into_iter();
    let mut items = values.flat_map(|v| v.to_str().unwrap_or("").split(','));
    items.any(|item| wanted(item.trim()))
}
