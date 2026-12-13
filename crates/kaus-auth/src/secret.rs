//! Turning a secret into something safe to store, and checking one against it.
//!
//! Two kinds of secret live here and they are hashed differently on purpose.
//!
//! A **user password** is chosen by a person, so its entropy is low and an
//! attacker holding the file can guess at it. It gets argon2id, which is slow
//! and memory-hard by design: the cost per guess is the defence.
//!
//! An **API key** is generated here from 256 bits of operating-system
//! randomness. There is no guessing attack to slow down -- an attacker would
//! need 2^255 tries on average whatever the hash costs -- so it gets SHA-256.
//! Using argon2 for these too would read as "more secure" and would buy
//! nothing, while making every authenticated request pay tens of milliseconds.
//! That is not a hypothetical cost: at argon2's default parameters it would
//! put a hard ceiling of a few hundred requests a second on the whole server.
//!
//! Both comparisons are constant-time. A comparison that returns early on the
//! first wrong byte leaks, through timing, how much of a guess was right, and
//! that is enough to recover a secret byte by byte.

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use base64::Engine as _;
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// How an API key is spelled on the wire: `id:secret`, base64'd, after
/// `Authorization: ApiKey `. The same shape Elasticsearch uses, so existing
/// clients and documentation carry over.
pub const API_KEY_SEPARATOR: char = ':';

/// A freshly generated API key: the secret in the clear, once, and the digest
/// to store. The clear text is returned to the caller and never kept.
pub struct NewApiKey {
    /// Give this to the client. It cannot be recovered from the store.
    pub secret: String,
    /// Put this in the credentials file.
    pub digest: String,
}

/// Generate an API key secret and the digest that verifies it.
pub fn generate_api_key() -> NewApiKey {
    // 32 bytes from the OS. `rand::rngs::OsRng` reads the platform CSPRNG
    // directly rather than a seeded userspace generator, so a forked or
    // restored process cannot repeat a key another one issued.
    let mut raw = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut raw);
    let secret = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    let digest = api_key_digest(&secret);
    NewApiKey { secret, digest }
}

/// The stored form of an API key secret.
pub fn api_key_digest(secret: &str) -> String {
    let d = Sha256::digest(secret.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(d)
}

/// Does this secret match that digest? Constant-time in the digest's length.
pub fn api_key_matches(secret: &str, digest: &str) -> bool {
    let want = api_key_digest(secret);
    // Lengths are equal for any two SHA-256 digests we produced, but a
    // corrupt file could hold something else, and `ct_eq` on unequal lengths
    // would panic rather than return false.
    if want.len() != digest.len() {
        return false;
    }
    want.as_bytes().ct_eq(digest.as_bytes()).into()
}

/// Hash a user password for storage. Slow on purpose: see the module comment.
pub fn hash_password(password: &str) -> Result<String, String> {
    let salt = SaltString::generate(&mut rand::rngs::OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| format!("hashing the password failed: {e}"))
}

/// Check a password against a stored argon2 hash.
///
/// A malformed stored hash is a failed verification, not an error that lets
/// the request through: a credentials file somebody has truncated or
/// hand-edited must not become a way in.
pub fn password_matches(password: &str, stored: &str) -> bool {
    match PasswordHash::new(stored) {
        Ok(parsed) => Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(e) => {
            tracing::warn!(error = %e, "a stored password hash could not be parsed; refusing it");
            false
        }
    }
}

/// Spend about as long as a real verification would, and return false.
///
/// Called when the named user does not exist. Without it, "no such user"
/// returns in microseconds while "wrong password" takes argon2's full cost,
/// and the difference tells an attacker which usernames are real -- which is
/// the first half of attacking a password.
pub fn waste_time_like_a_verification() -> bool {
    // A real argon2 hash of a fixed password, made once on first use. It has
    // to be a hash this build can actually parse and verify: a hand-written
    // constant that failed to parse would return early from the error path,
    // costing nothing, and the timing channel it exists to close would still
    // be open.
    static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let stored = DUMMY
        .get_or_init(|| hash_password("the password that made the dummy hash").unwrap_or_default());
    // Deliberately not that password, so this can never return true.
    password_matches("not the password that made the dummy hash", stored)
}

/// A stable, non-reversible key for the verification cache.
///
/// The cache remembers that one exact credential verified, so the key has to
/// cover the secret as well as the name -- keyed by name alone, a wrong
/// password would hit the entry a right one left behind. The secret is hashed
/// rather than kept so that a memory dump does not hand over live passwords.
pub fn cache_key(principal: &str, secret: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    // Length-prefixed, so that ("ab", "c") and ("a", "bc") cannot collide.
    h.update((principal.len() as u64).to_le_bytes());
    h.update(principal.as_bytes());
    h.update(secret.as_bytes());
    h.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_key_verifies_against_its_own_digest() {
        let k = generate_api_key();
        assert!(api_key_matches(&k.secret, &k.digest));
    }

    #[test]
    fn another_key_does_not() {
        let a = generate_api_key();
        let b = generate_api_key();
        assert!(!api_key_matches(&a.secret, &b.digest));
    }

    #[test]
    fn two_generated_keys_differ() {
        // A generator seeded the same way every start would hand every
        // deployment the same keys.
        let a = generate_api_key();
        let b = generate_api_key();
        assert_ne!(a.secret, b.secret);
        assert!(
            a.secret.len() >= 40,
            "256 bits should not encode this short"
        );
    }

    #[test]
    fn a_password_verifies_against_its_hash() {
        let h = hash_password("correct horse battery staple").unwrap();
        assert!(password_matches("correct horse battery staple", &h));
        assert!(!password_matches("Correct horse battery staple", &h));
    }

    #[test]
    fn the_same_password_hashes_differently_each_time() {
        // Equal hashes would mean no salt, which makes the file answer
        // "which of these users share a password" at a glance.
        let a = hash_password("same").unwrap();
        let b = hash_password("same").unwrap();
        assert_ne!(a, b);
        assert!(password_matches("same", &a));
        assert!(password_matches("same", &b));
    }

    #[test]
    fn a_corrupt_stored_hash_refuses_rather_than_admits() {
        assert!(!password_matches("anything", ""));
        assert!(!password_matches("anything", "not-a-hash"));
        assert!(!password_matches("anything", "$argon2id$truncated"));
    }

    #[test]
    fn a_digest_of_the_wrong_length_refuses() {
        let k = generate_api_key();
        assert!(!api_key_matches(&k.secret, "short"));
    }

    #[test]
    fn the_dummy_verification_always_fails() {
        assert!(!waste_time_like_a_verification());
    }

    #[test]
    fn cache_keys_separate_the_name_from_the_secret() {
        assert_ne!(cache_key("ab", "c"), cache_key("a", "bc"));
        assert_eq!(cache_key("a", "b"), cache_key("a", "b"));
        assert_ne!(cache_key("a", "b"), cache_key("a", "B"));
    }
}
