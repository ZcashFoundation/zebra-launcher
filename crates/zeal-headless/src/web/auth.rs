//! The website's tokens (docs/HEADLESS.md, "Config"): `zeal-headless token` makes one, and
//! `headless.toml` holds only its sha256.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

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
}

impl std::fmt::Debug for TokenHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenHash(…)")
    }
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
