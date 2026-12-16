//! The website (docs/HEADLESS.md, "The website"): the desktop's interface, served to a browser
//! signed in with a token.

pub mod assets;
pub mod auth;

use std::future::ready;

use hyper::{Method, Request, StatusCode, header, http::uri::Authority};
use launcher_core::http::{self, Answer};
use tokio::{net::TcpListener, task::JoinHandle};

use crate::config::Web;
use assets::{Assets, EMBEDDED};

/// The website's connections at once: a new one past them is closed until one ends.
const CONNECTIONS: usize = 64;
/// The longest path and query a request may have, in bytes: 414 past them.
const MAX_PATH: usize = 256;
const MAX_QUERY: usize = 512;

/// Serves the website at `web.listen` until the task returned is aborted, once an admin token
/// is set. An address that cannot be bound is logged, and Zeal runs without the website.
pub async fn spawn(web: &Web) -> Option<JoinHandle<()>> {
    let addr = web.listen.filter(|_| web.admin.is_some())?;
    let listener = match TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(err) => {
            tracing::warn!(%addr, %err, "the website could not listen: Zeal runs without it");
            return None;
        }
    };
    tracing::info!(%addr, "the website listens");
    let site = |request| ready(route(&EMBEDDED, &request));
    Some(tokio::spawn(http::serve(listener, CONNECTIONS, site)))
}

/// The answer to `request` from `site`.
fn route<B>(site: &Assets, request: &Request<B>) -> Answer {
    // One `Host`, a name or an IP with an optional port, and nothing more.
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let host = hosts.next().filter(|_| hosts.next().is_none());
    let host = host.and_then(|host| Authority::try_from(host.as_bytes()).ok());
    let bare = |a: &Authority| a.port_u16().is_some() || a.as_str() == a.host();
    let (uri, refuse) = (request.uri(), |status, body| site.answer(status, body, &[]));
    if !host.is_some_and(|host| !host.as_str().contains('@') && bare(&host)) {
        return refuse(StatusCode::BAD_REQUEST, b"send one Host: a name and a port");
    }
    if uri.path().len() > MAX_PATH || uri.query().map_or(0, str::len) > MAX_QUERY {
        return refuse(StatusCode::URI_TOO_LONG, b"the path or query is too long");
    }
    if request.method() != Method::GET {
        let allow = [(header::ALLOW, "GET")];
        return site.answer(StatusCode::METHOD_NOT_ALLOWED, b"GET only", &allow);
    }
    let found = site.serve(uri.path(), request);
    found.unwrap_or_else(|| refuse(StatusCode::NOT_FOUND, b"not found"))
}

#[cfg(test)]
mod embed;
#[cfg(test)]
mod tests;
