//! PKCE (RFC 7636), `S256` only, and random values for codes and tokens.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};

/// A URL-safe random string from `bytes` random bytes.
pub fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    OsRng.fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

/// base64url(SHA-256(input)) without padding.
pub fn s256(input: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(input.as_bytes()))
}

fn is_unreserved(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~')
}

/// A challenge is the 43-character base64url form of a SHA-256 hash.
pub fn valid_challenge(challenge: &str) -> bool {
    challenge.len() == 43
        && challenge
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Whether `verifier` is well formed (43–128 unreserved characters) and
/// hashes to `challenge`.
pub fn verify(verifier: &str, challenge: &str) -> bool {
    if !(43..=128).contains(&verifier.len()) || !verifier.chars().all(is_unreserved) {
        return false;
    }
    constant_time_eq(s256(verifier).as_bytes(), challenge.as_bytes())
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_s256_challenges() {
        // Challenge computed independently: base64url(sha256(verifier)).
        let verifier = "dBjftJeZ4CVP-mJ92K1z9RGeEuR_kZtYbRSkDgdWgJE";
        let challenge = "Nx_sAGtMxcHhX641t0eyE4qI-pViPOdDuT2yTjJ7KuQ";
        assert!(valid_challenge(challenge));
        assert!(verify(verifier, challenge));
        assert!(!verify(
            "dBjftJeZ4CVP-mJ92K1z9RGeEuR_kZtYbRSkDgdWgJF",
            challenge
        ));
        assert!(!verify("short", challenge));
    }

    #[test]
    fn random_tokens_differ() {
        assert_ne!(random_token(32), random_token(32));
        assert_eq!(random_token(32).len(), 43);
    }
}
