//! The website's tokens and sessions (docs/WEB.md, "Tokens", "Sessions"): `zeal-headless token`
//! makes a token, `headless.toml` holds only its sha256, and a sign-in with it gives a session.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hyper::{HeaderMap, header, http::uri::Authority};
use launcher_types::web::Role;
use sha2::{Digest, Sha256};
use tokio::{sync::watch, time::Instant};

use crate::config::{Config, Web};

/// The cookie through an https origin: `__Host-` keeps it to this host, path `/` and https.
const HOST_COOKIE: &str = "__Host-zeal";

/// 32 bytes from the operating system's generator, as base64url without padding: 43 characters.
pub fn random() -> Result<String, getrandom::Error> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// A token's sha256, as 64 lowercase hex digits. It is not a secret, but it is never served or
/// printed: its `Debug` hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct TokenHash(String);

impl TokenHash {
    /// The hash of `token`, its prefix included.
    pub fn of(token: &str) -> Self {
        Self(format!("{:x}", Sha256::digest(token)))
    }

    /// The hash as `headless.toml` holds it, `sha256:` and 64 lowercase hex digits, else `None`.
    pub fn parse(text: &str) -> Option<Self> {
        let hex = text.strip_prefix("sha256:")?;
        let lower = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        (hex.len() == 64 && hex.bytes().all(lower)).then(|| Self(hex.into()))
    }

    /// The hash as `headless.toml` holds it.
    pub fn in_file(&self) -> String {
        format!("sha256:{}", self.0)
    }

    /// The role of the key of `web` that holds this hash, if one does: the key's, never the
    /// token's prefix's.
    pub fn role(&self, web: &Web) -> Option<Role> {
        let keys = [(Role::Admin, &web.admin), (Role::Viewer, &web.viewer)];
        let held =
            |(role, hash): (Role, &Option<Self>)| (hash.as_ref() == Some(self)).then_some(role);
        keys.into_iter().find_map(held)
    }
}

impl std::fmt::Debug for TokenHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenHash(…)")
    }
}

/// A session's id, 32 random bytes as base64url, which only its cookie carries: its `Debug`
/// hides it, and it has no `Display`.
pub struct SessionId(pub String);

impl std::fmt::Debug for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionId(…)")
    }
}

/// How long a session of `role` lasts from its sign-in, whatever it does meanwhile, and the most
/// sessions of it at once.
fn limits(role: Role) -> (Duration, usize) {
    match role {
        Role::Admin => (Duration::from_secs(8 * 3600), 8),
        Role::Viewer => (Duration::from_secs(24 * 3600), 32),
    }
}

/// A signed-in session, kept under its id's sha256, which is no cookie.
#[derive(Clone)]
pub struct Session {
    pub role: Role,
    /// The hash of its token: it ends once its role's key holds another.
    token: TokenHash,
    /// The `Host` it signed in through: it answers through no other.
    host: String,
    /// Its number in the logs: `s<n>`.
    pub n: u64,
    pub expires: Instant,
}

/// The sessions, in memory only: a restart signs everyone out. The table changes only in
/// `send_modify`, which awaits nothing, and no borrow of it or of the config outlives a
/// statement.
pub struct Sessions {
    table: watch::Sender<HashMap<[u8; 32], Session>>,
    /// The newest `headless.toml` loaded, whose `[web]` keys hold the tokens' hashes.
    config: watch::Receiver<Arc<Config>>,
    next: AtomicU64,
    /// Whether a token whose prefix names the other role was logged: it is, once.
    misnamed: AtomicBool,
}

impl Sessions {
    pub fn new(config: watch::Receiver<Arc<Config>>) -> Self {
        let sessions = Self {
            table: watch::Sender::new(HashMap::new()),
            config,
            next: AtomicU64::new(1),
            misnamed: AtomicBool::new(false),
        };
        let (purged, mut reloads) = (sessions.table.clone(), sessions.config.clone());
        // A key's new hash ends its sessions for good: the old one put back revives none.
        tokio::spawn(async move {
            while reloads.changed().await.is_ok() {
                let web = Arc::clone(&reloads.borrow_and_update());
                purged.send_modify(|t| t.retain(|_, s| s.token.role(&web.web) == Some(s.role)));
            }
        });
        sessions
    }

    /// A new session for `token` through `host`, with a new id, and how long it lasts. `None`
    /// for a token of the wrong prefix or length, that no key holds, or whose prefix names the
    /// other key's role. Ended and expired sessions go first, then the role's oldest when it has
    /// its most: 8 admins, 32 viewers.
    pub fn sign_in(&self, token: &str, host: &str) -> Option<(SessionId, Duration)> {
        let named = match (token.get(..7)?, token.len()) {
            ("zeal_a_", 50) => Role::Admin,
            ("zeal_v_", 50) => Role::Viewer,
            _ => return None,
        };
        let (config, token) = (Arc::clone(&self.config.borrow()), TokenHash::of(token));
        let role = token.role(&config.web)?;
        if role != named {
            if !self.misnamed.swap(true, Relaxed) {
                let (named, key) = (named.as_str(), role.as_str());
                tracing::warn!("web: a {named} token matches {key}_token; fix headless.toml");
            }
            return None;
        }
        let Ok(id) = random() else {
            tracing::error!("web: the system gave no random bytes for a session");
            return None;
        };
        let ((lasts, most), now) = (limits(role), Instant::now());
        let n = self.next.fetch_add(1, Relaxed);
        let session = Session {
            role,
            token,
            host: host.into(),
            n,
            expires: now + lasts,
        };
        self.table.send_modify(|table| {
            table.retain(|_, s| now < s.expires && s.token.role(&config.web) == Some(s.role));
            let mine = table.iter().filter(|(_, s)| s.role == role);
            if mine.clone().count() >= most {
                let oldest = mine.min_by_key(|(_, s)| s.n).map(|(key, _)| *key);
                table.retain(|key, _| Some(*key) != oldest);
            }
            table.insert(Sha256::digest(&id).into(), session);
        });
        tracing::info!("web: s{n} {} signed in", role.as_str());
        Some((SessionId(id), lasts))
    }

    /// The session `headers` present through `host`, and its key: by `__Host-zeal`, then on
    /// `loopback` by `zeal-<port>`, no other name (a sibling site's `zeal`). One that expired,
    /// came through another host, or whose role's key holds another hash is none.
    pub fn find(
        &self,
        headers: &HeaderMap,
        host: &Authority,
        loopback: bool,
    ) -> Option<([u8; 32], Session)> {
        let cookies: Vec<&str> = (headers.get_all(header::COOKIE).iter())
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';').map(str::trim))
            .collect();
        let names = [Some(HOST_COOKIE.to_string()), loopback.then(|| local(host))];
        let ids = names.iter().flatten().flat_map(|name| {
            (cookies.iter()).filter_map(move |c| c.strip_prefix(name.as_str())?.strip_prefix('='))
        });
        ids.map(|id| Sha256::digest(id).into()).find_map(|key| {
            let session = self.table.borrow().get(&key).cloned()?;
            let current = session.token.role(&self.config.borrow().web) == Some(session.role);
            let live = current && Instant::now() < session.expires;
            let ours = live && session.host.eq_ignore_ascii_case(host.as_str());
            ours.then_some((key, session))
        })
    }

    /// Ends the session `key` holds, `session`.
    pub fn sign_out(&self, key: &[u8; 32], session: &Session) {
        self.table.send_modify(|table| drop(table.remove(key)));
        tracing::info!("web: s{} {} signed out", session.n, session.role.as_str());
    }
}

/// The `Set-Cookie` that keeps `id` for `secs`, or clears the cookie with 0: through an https
/// origin `__Host-zeal`, `Secure`; through a loopback http one `zeal-<port>`, so that tunnels to
/// two ports keep a cookie each.
pub fn cookie(secure: bool, host: &Authority, id: &str, secs: u64) -> String {
    let (name, secure) = match secure {
        true => (HOST_COOKIE.into(), "; Secure"),
        false => (local(host), ""),
    };
    format!("{name}={id}; Path=/{secure}; HttpOnly; SameSite=Strict; Max-Age={secs}")
}

/// `zeal-<port>` for `host`, port 80 when it names none.
fn local(host: &Authority) -> String {
    format!("zeal-{}", host.port_u16().unwrap_or(80))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hash_reads_back_as_the_file_holds_it_and_debug_hides_it() {
        let abc = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(TokenHash::of("abc").in_file(), abc);
        assert_eq!(TokenHash::parse(abc), Some(TokenHash::of("abc")));
        assert_eq!(format!("{:?}", TokenHash::of("abc")), "TokenHash(…)");
        let upper = format!("sha256:{}", abc[7..].to_uppercase());
        let long = format!("{abc}0");
        let not_hex = format!("sha256:{}", "g".repeat(64));
        for bad in [
            &abc[7..],
            &upper,
            &abc[..70],
            &long,
            &not_hex,
            "",
            "sha256:",
        ] {
            assert_eq!(TokenHash::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn random_gives_43_url_safe_characters() {
        let (a, b) = (random().expect("random bytes"), random().expect("again"));
        assert_eq!(a.len(), 43);
        let url_safe = |c: char| c.is_ascii_alphanumeric() || "-_".contains(c);
        assert!(a.chars().all(url_safe), "{a}");
        assert_ne!(a, b);
    }
}
